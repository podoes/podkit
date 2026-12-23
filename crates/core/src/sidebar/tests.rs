use serde_json::json;

use super::*;
use crate::auth::permission;
use crate::deployments::DeploymentStatus;
use crate::tests::{call, db_test, state, user_with_team};

struct World {
	db: PgPool,
	user: UserId,
	team: TeamId,
	perms: Permissions,
	project: ProjectId,
	apps: Vec<ResourceRef>,
}

/// A team with a project holding `apps` applications.
async fn world(app: &axum::Router, db: &PgPool, name: &str, apps: usize) -> World {
	let (token, team) = user_with_team(app, name).await;
	let base = format!("/api/v1/teams/{team}/projects");
	let (_, project) = call(
		app,
		"POST",
		&base,
		Some(&token),
		Some(json!({ "name": name, "slug": name })),
	)
	.await;
	let project = project["id"].as_i64().unwrap();
	let server = crate::tests::server_id(db, team).await;
	let mut made = Vec::new();
	for n in 0..apps {
		let (s, body) = call(
			app,
			"POST",
			&format!("{base}/{project}/applications"),
			Some(&token),
			Some(json!({ "name": format!("a{n}"), "slug": format!("a{n}"), "server_id": server, "image": "nginx:1.27", "container_port": 80 })),
		)
		.await;
		assert!(s.is_success(), "{body}");
		made.push(ResourceRef {
			kind: ResourceKind::Application,
			id: body["id"].as_i64().unwrap(),
		});
	}
	let user: i64 = sqlx::query_scalar("SELECT user_id FROM team_members WHERE team_id = $1")
		.bind(team)
		.fetch_one(db)
		.await
		.unwrap();
	let (user, team) = (UserId(user), TeamId(team));
	World {
		db: db.clone(),
		user,
		team,
		perms: permission::granted(db, user, team).await.unwrap(),
		project: ProjectId(project),
		apps: made,
	}
}

async fn app(db: &PgPool) -> axum::Router {
	crate::routes::routes(state(db.clone())).await.unwrap()
}

impl World {
	async fn prefs(&self) -> Prefs {
		load(&self.db, self.user, self.team).await.unwrap()
	}

	async fn favourite(&self, r: ResourceRef, on: bool) -> AppResult<()> {
		set_favourite(&self.db, &self.perms, self.user, self.team, r, on).await
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn favourites_keep_their_order_and_recents_are_newest_first(db: PgPool) {
	let router = app(&db).await;
	let w = world(&router, &db, "alice", 3).await;
	let [a, b, c] = [w.apps[0], w.apps[1], w.apps[2]];
	w.favourite(b, true).await.unwrap();
	w.favourite(a, true).await.unwrap();
	// Adding one again leaves it where it was.
	w.favourite(b, true).await.unwrap();
	assert_eq!(w.prefs().await.favourites, [b, a]);
	w.favourite(b, false).await.unwrap();
	assert_eq!(w.prefs().await.favourites, [a]);

	for r in [a, c] {
		record_open(&db, &w.perms, w.user, w.team, r).await.unwrap();
	}
	assert_eq!(w.prefs().await.recents, [c, a]);
	clear_recents(&db, w.user, w.team).await.unwrap();
	let prefs = w.prefs().await;
	assert!(prefs.recents.is_empty());
	assert_eq!(prefs.favourites, [a], "clearing recents keeps the rest");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn folders_are_stored_only_once_something_changes(db: PgPool) {
	let router = app(&db).await;
	let w = world(&router, &db, "alice", 3).await;
	sqlx::query(
		"INSERT INTO databases (id, project_id, server_id, name, engine, version, credentials, environment_id)
		 SELECT 7001, project_id, server_id, 'store', 'postgres', '17', '\\x00', environment_id
		 FROM applications LIMIT 1",
	)
	.execute(&db)
	.await
	.unwrap();
	let store = ResourceRef {
		kind: ResourceKind::Database,
		id: 7001,
	};
	let mut all = w.apps.clone();
	all.push(store);
	let defaults = default_folders(w.project, &all);
	assert_eq!(
		defaults.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
		["Apps", "Data"]
	);
	assert!(default_folders(w.project, &all[..3]).is_empty());
	assert_eq!(w.prefs().await, Prefs::default(), "nothing is written");

	// Closing a default folder stores both, with what they held.
	change_folder(
		&db,
		&w.perms,
		w.user,
		w.team,
		w.project,
		DEFAULT_DATA,
		FolderChange::Open(false),
	)
	.await
	.unwrap();
	let prefs = w.prefs().await;
	assert_eq!(prefs.arranged, [w.project]);
	assert_eq!(prefs.folders.len(), 2);
	assert_eq!(prefs.folders[0].members, w.apps);
	assert_eq!(prefs.folders[1].members, [store]);
	assert!(!prefs.folders[1].open);

	// Moving, taking out and removing the folder keep the resources.
	let apps = prefs.folders[0].id;
	move_to(&db, &w.perms, w.user, w.team, store, Some(apps))
		.await
		.unwrap();
	assert_eq!(w.prefs().await.folders[0].members.len(), 4);
	move_to(&db, &w.perms, w.user, w.team, store, None)
		.await
		.unwrap();
	assert_eq!(w.prefs().await.folders[0].members, w.apps);
	for f in &prefs.folders {
		change_folder(
			&db,
			&w.perms,
			w.user,
			w.team,
			w.project,
			f.id,
			FolderChange::Delete,
		)
		.await
		.unwrap();
	}
	let prefs = w.prefs().await;
	assert!(prefs.folders.is_empty());
	assert_eq!(prefs.arranged, [w.project], "the defaults stay gone");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn another_teams_ids_are_refused(db: PgPool) {
	let router = app(&db).await;
	let mine = world(&router, &db, "alice", 1).await;
	let theirs = world(&router, &db, "bob", 1).await;
	let foreign = theirs.apps[0];
	let folder = create_folder(
		&db,
		&theirs.perms,
		theirs.user,
		theirs.team,
		theirs.project,
		"Bob's",
	)
	.await
	.unwrap();

	let refused = |r: AppResult<()>| assert!(r.is_err(), "{r:?}");
	refused(mine.favourite(foreign, true).await);
	refused(mine.favourite(foreign, false).await);
	refused(move_to(&db, &mine.perms, mine.user, mine.team, foreign, None).await);
	refused(
		move_to(
			&db,
			&mine.perms,
			mine.user,
			mine.team,
			mine.apps[0],
			Some(folder),
		)
		.await,
	);
	refused(
		create_folder(&db, &mine.perms, mine.user, mine.team, theirs.project, "x")
			.await
			.map(|_| ()),
	);
	for change in [
		FolderChange::Rename("mine now"),
		FolderChange::Open(false),
		FolderChange::Delete,
	] {
		for project in [theirs.project, mine.project] {
			refused(
				change_folder(
					&db,
					&mine.perms,
					mine.user,
					mine.team,
					project,
					folder,
					change,
				)
				.await,
			);
		}
	}
	record_open(&db, &mine.perms, mine.user, mine.team, foreign)
		.await
		.unwrap();
	assert_eq!(mine.prefs().await, Prefs::default());
	assert_eq!(theirs.prefs().await.folders[0].name, "Bob's");
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn rows_go_with_the_resource_the_project_and_the_membership(db: PgPool) {
	let router = app(&db).await;
	let w = world(&router, &db, "alice", 2).await;
	w.favourite(w.apps[0], true).await.unwrap();
	w.favourite(w.apps[1], true).await.unwrap();
	create_folder(&db, &w.perms, w.user, w.team, w.project, "Mine")
		.await
		.unwrap();
	let count = async |table: &str| -> i64 {
		sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
			.fetch_one(&db)
			.await
			.unwrap()
	};
	sqlx::query("DELETE FROM applications WHERE id = $1")
		.bind(w.apps[0].id)
		.execute(&db)
		.await
		.unwrap();
	assert_eq!(w.prefs().await.favourites, [w.apps[1]]);
	sqlx::query("DELETE FROM projects WHERE id = $1")
		.bind(w.project)
		.execute(&db)
		.await
		.unwrap();
	assert_eq!(count("sidebar_folders").await, 0);
	assert_eq!(count("sidebar_spaces").await, 0);
	assert_eq!(count("sidebar_resources").await, 0);

	sqlx::query("DELETE FROM teams WHERE id = $1")
		.bind(w.team)
		.execute(&db)
		.await
		.unwrap();
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_card_follows_the_newest_deployment_of_the_teams_own_applications(db: PgPool) {
	let router = app(&db).await;
	let w = world(&router, &db, "alice", 1).await;
	let theirs = world(&router, &db, "bob", 1).await;
	let deploy = async |id: i64, application: i64, status: &str, finished: &str| {
		sqlx::query(sqlx::AssertSqlSafe(format!(
			"INSERT INTO deployments (id, application_id, status, finished_at)
			 SELECT $1, id, '{status}', {finished} FROM applications WHERE id = $2"
		)))
		.bind(id)
		.bind(application)
		.execute(&db)
		.await
		.unwrap();
	};
	let live = async |dismissed| live_deploy(&db, &w.perms, w.team, dismissed).await.unwrap();
	deploy(1, theirs.apps[0].id, "building", "NULL").await;
	assert_eq!(live(None).await, None, "another team's deployment");

	deploy(2, w.apps[0].id, "building", "NULL").await;
	let card = live(None).await.unwrap();
	assert_eq!((card.id, card.name.as_str()), (2, "a0"));
	assert_eq!(live(Some(2)).await, None, "closed by the person");

	// An old failure that was deployed again says nothing.
	sqlx::query("UPDATE deployments SET status = 'failed', finished_at = NOW() WHERE id = 2")
		.execute(&db)
		.await
		.unwrap();
	assert_eq!(live(None).await.unwrap().status, DeploymentStatus::Failed);
	deploy(3, w.apps[0].id, "running", "NOW() - INTERVAL '1 hour'").await;
	assert_eq!(live(None).await, None);
	assert_eq!(
		wrong_count(&db, &w.perms, w.team).await.unwrap(),
		Wrong::default()
	);
	sqlx::query(
		"INSERT INTO uptime_checks (id, team_id, name, kind, url, state)
		VALUES (1, $1, 'down', 'http', 'http://a.test', 'down'),
			(2, $1, 'up', 'http', 'http://b.test', 'up')",
	)
	.bind(w.team)
	.execute(&db)
	.await
	.unwrap();
	let wrong = wrong_count(&db, &w.perms, w.team).await.unwrap();
	assert_eq!((wrong.checks, wrong.jobs, wrong.total()), (1, 0, 1));
}
