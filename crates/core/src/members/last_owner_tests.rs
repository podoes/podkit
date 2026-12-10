//! A team never ends up with no Owner, whatever runs at the same moment.
//! `cargo test -p podkit-core --lib -- members::last_owner_tests`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::Barrier;

use crate::admin::service as admin;
use crate::error::ServerError;
use crate::ids::{AuthProviderId, RoleId, TeamId, TeamMemberId, UserId};
use crate::members::service as members;
use crate::sso::providers::{GroupRole, Provider};
use crate::sso::{Kind, signin};
use crate::state::AppState;
use crate::tests::{db_test, state, user_with_team};

const OWNER: RoleId = RoleId(1);
const MEMBER: RoleId = RoleId(2);
const ROUNDS: usize = 15;

struct World {
	db: PgPool,
	st: AppState,
	/// The administrator: the only one who deletes accounts.
	admin: UserId,
	next: i64,
}

/// A team with two Owners.
struct Pair {
	team: TeamId,
	a: UserId,
	b: UserId,
}

impl World {
	async fn new(db: PgPool) -> Self {
		let st = state(db.clone());
		let app = crate::routes::routes(st.clone()).await.unwrap();
		user_with_team(&app, "root").await;
		let admin = UserId(crate::tests::user_id(&db, "root").await);
		Self {
			db,
			st,
			admin,
			next: 0,
		}
	}

	async fn user(&mut self, name: String) -> UserId {
		let id = UserId::generate();
		sqlx::query("INSERT INTO users (id, name, email, password_hash) VALUES ($1, $2, $3, 'x')")
			.bind(id.0)
			.bind(&name)
			.bind(format!("{name}@example.com"))
			.execute(&self.db)
			.await
			.unwrap();
		id
	}

	async fn pair(&mut self) -> Pair {
		self.next += 1;
		let n = self.next;
		let team = TeamId::generate();
		sqlx::query("INSERT INTO teams (id, name, slug, logo) VALUES ($1, $2, $2, '')")
			.bind(team.0)
			.bind(format!("t{n}"))
			.execute(&self.db)
			.await
			.unwrap();
		let a = self.user(format!("a{n}")).await;
		let b = self.user(format!("b{n}")).await;
		for user in [a, b] {
			sqlx::query(
				"INSERT INTO team_members (id, team_id, user_id, role_id) VALUES ($1, $2, $3, $4)",
			)
			.bind(TeamMemberId::generate().0)
			.bind(team.0)
			.bind(user.0)
			.bind(OWNER.0)
			.execute(&self.db)
			.await
			.unwrap();
		}
		Pair { team, a, b }
	}

	async fn owners(&self, team: TeamId) -> i64 {
		sqlx::query_scalar("SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND role_id = $2")
			.bind(team.0)
			.bind(OWNER.0)
			.fetch_one(&self.db)
			.await
			.unwrap()
	}

	async fn demote(&self, team: TeamId, by: UserId, whom: UserId) -> Result<(), ServerError> {
		members::update_role(&self.db, by, team, whom, MEMBER).await
	}

	async fn remove(&self, whom: UserId) -> Result<(), ServerError> {
		admin::delete_user(&self.db, self.admin, whom).await
	}

	/// The identity provider of `team` maps the group `staff` to Member; `whom` signs in with it.
	/// Whether their role moved.
	async fn sso_demote(&self, team: TeamId, whom: UserId) -> bool {
		let provider = Provider {
			id: AuthProviderId(0),
			team: Some(team),
			kind: Kind::Oidc,
			slug: "corp".to_owned(),
			name: "Corp".to_owned(),
			issuer: None,
			client_id: "c".to_owned(),
			scopes: String::new(),
			jit: true,
			allow_unverified_email: false,
			group_claim: Some("groups".to_owned()),
			group_roles: vec![GroupRole {
				group: "staff".to_owned(),
				role_id: MEMBER,
			}],
			enabled: true,
		};
		signin::apply_groups(&self.st, &provider, whom, &["staff".to_owned()])
			.await
			.unwrap();
		sqlx::query_scalar::<_, i64>(
			"SELECT role_id FROM team_members WHERE team_id = $1 AND user_id = $2",
		)
		.bind(team.0)
		.bind(whom.0)
		.fetch_optional(&self.db)
		.await
		.unwrap()
			== Some(MEMBER.0)
	}
}

/// What a refusal looks like when the other operation got there first: the sentence the person
/// reads, or the account no longer being the caller's to use.
fn refused(e: &ServerError) -> bool {
	match e {
		ServerError::Validation(m) => {
			m.contains("only Owner")
				|| m.contains("can do more than you")
				|| m == "member not found"
		}
		ServerError::Conflict(m) => m.contains("is the only Owner of"),
		ServerError::Forbidden | ServerError::NotFound => true,
		_ => false,
	}
}

/// Runs both at the same instant.
async fn together<A, B>(
	a: impl FnOnce() -> A + Send + 'static,
	b: impl FnOnce() -> B + Send + 'static,
) -> (A::Output, B::Output)
where
	A: Future + Send + 'static,
	B: Future + Send + 'static,
	A::Output: Send + 'static,
	B::Output: Send + 'static,
{
	let barrier = Arc::new(Barrier::new(2));
	let (b1, b2) = (barrier.clone(), barrier);
	let x = tokio::spawn(async move {
		b1.wait().await;
		a().await
	});
	let y = tokio::spawn(async move {
		b2.wait().await;
		b().await
	});
	(x.await.unwrap(), y.await.unwrap())
}

fn arc(w: &World) -> Arc<World> {
	Arc::new(World {
		db: w.db.clone(),
		st: w.st.clone(),
		admin: w.admin,
		next: 0,
	})
}

/// Exactly one of the two went through, the other was refused in words, and an Owner is left.
fn judge(label: &str, ok: [bool; 2], errors: &[Option<ServerError>; 2], owners: i64) {
	assert_eq!(owners, 1, "{label}: one Owner is left (ok: {ok:?})");
	assert_eq!(
		ok.iter().filter(|o| **o).count(),
		1,
		"{label}: exactly one goes through ({ok:?}, {errors:?})"
	);
	for e in errors.iter().flatten() {
		assert!(refused(e), "{label}: unexpected refusal {e:?}");
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn two_owners_demoting_each_other_leave_one(db: PgPool) {
	let mut w = World::new(db).await;
	for round in 0..ROUNDS {
		let p = w.pair().await;
		let (x, y) = (arc(&w), arc(&w));
		let (t, a, b) = (p.team, p.a, p.b);
		let (r1, r2) = together(
			move || async move { x.demote(t, a, b).await },
			move || async move { y.demote(t, b, a).await },
		)
		.await;
		judge(
			&format!("round {round}"),
			[r1.is_ok(), r2.is_ok()],
			&[r1.err(), r2.err()],
			w.owners(t).await,
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_demotion_beside_the_removal_of_an_owner_leaves_one(db: PgPool) {
	let mut w = World::new(db).await;
	for round in 0..ROUNDS {
		let p = w.pair().await;
		let (x, y) = (arc(&w), arc(&w));
		let (t, a, b) = (p.team, p.a, p.b);
		let (r1, r2) = together(
			move || async move { x.demote(t, a, b).await },
			move || async move { y.remove(a).await },
		)
		.await;
		judge(
			&format!("demote vs remove, round {round}"),
			[r1.is_ok(), r2.is_ok()],
			&[r1.err(), r2.err()],
			w.owners(t).await,
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn an_owner_removed_while_they_demote_the_other_leaves_one(db: PgPool) {
	let mut w = World::new(db).await;
	for round in 0..ROUNDS {
		let p = w.pair().await;
		let (x, y) = (arc(&w), arc(&w));
		let (t, a, b) = (p.team, p.a, p.b);
		let (r1, r2) = together(
			move || async move { x.remove(b).await },
			move || async move { y.demote(t, b, a).await },
		)
		.await;
		judge(
			&format!("remove vs demote, round {round}"),
			[r1.is_ok(), r2.is_ok()],
			&[r1.err(), r2.err()],
			w.owners(t).await,
		);
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_demotion_beside_a_group_change_leaves_one(db: PgPool) {
	let mut w = World::new(db).await;
	for round in 0..ROUNDS {
		let p = w.pair().await;
		let (x, y) = (arc(&w), arc(&w));
		let (t, a, b) = (p.team, p.a, p.b);
		let (r1, r2) = together(
			move || async move { x.demote(t, a, b).await },
			move || async move { y.sso_demote(t, a).await },
		)
		.await;
		let owners = w.owners(t).await;
		assert_eq!(owners, 1, "round {round}: one Owner is left");
		assert!(
			u8::from(r1.is_ok()) + u8::from(r2) == 1,
			"round {round}: exactly one change happens ({r1:?}, {r2})"
		);
		if let Err(e) = r1 {
			assert!(refused(&e), "round {round}: {e:?}");
		}
	}
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn a_group_change_beside_the_removal_of_an_owner_leaves_one(db: PgPool) {
	let mut w = World::new(db).await;
	for round in 0..ROUNDS {
		let p = w.pair().await;
		let (x, y) = (arc(&w), arc(&w));
		let (t, a, b) = (p.team, p.a, p.b);
		let (r1, r2) = together(
			move || async move { x.sso_demote(t, a).await },
			move || async move { y.remove(b).await },
		)
		.await;
		assert_eq!(w.owners(t).await, 1, "round {round}");
		assert!(
			u8::from(r1) + u8::from(r2.is_ok()) == 1,
			"round {round}: exactly one change happens ({r1}, {r2:?})"
		);
		if let Err(e) = r2 {
			assert!(refused(&e), "round {round}: {e:?}");
		}
	}
}

/// Holds the team's lock the way a writer in flight does, and demotes `p.b` in that transaction.
async fn busy_writer(db: &PgPool, p: &Pair) -> sqlx::Transaction<'static, sqlx::Postgres> {
	let mut tx = db.begin().await.unwrap();
	super::lock_team(&mut tx, p.team).await.unwrap();
	sqlx::query("UPDATE team_members SET role_id = $3 WHERE team_id = $1 AND user_id = $2")
		.bind(p.team.0)
		.bind(p.b.0)
		.bind(MEMBER.0)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx
}

/// Every writer of a role waits for the team's lock, then sees what the holder did.
async fn waits<T: std::fmt::Debug + Send + 'static>(
	db: &PgPool,
	p: &Pair,
	op: impl Future<Output = T> + Send + 'static,
) -> T {
	let tx = busy_writer(db, p).await;
	let task = tokio::spawn(op);
	tokio::time::sleep(Duration::from_millis(400)).await;
	assert!(!task.is_finished(), "the writer did not wait for the lock");
	tx.commit().await.unwrap();
	task.await.unwrap()
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn every_writer_of_a_role_waits_for_the_team_lock(db: PgPool) {
	let mut w = World::new(db).await;
	let w2 = arc(&w);

	let p = w.pair().await;
	let (t, a, b) = (p.team, p.a, p.b);
	let x = w2.clone();
	let r = waits(&w.db, &p, async move { x.demote(t, b, a).await }).await;
	assert!(matches!(&r, Err(e) if refused(e)), "{r:?}");
	assert_eq!(w.owners(t).await, 1);

	let p = w.pair().await;
	let (t, a) = (p.team, p.a);
	let x = w2.clone();
	let r = waits(&w.db, &p, async move { x.remove(a).await }).await;
	assert!(
		matches!(&r, Err(ServerError::Conflict(m)) if m.contains("only Owner")),
		"{r:?}"
	);
	assert_eq!(w.owners(t).await, 1);

	let p = w.pair().await;
	let (t, a) = (p.team, p.a);
	let x = w2.clone();
	let moved = waits(&w.db, &p, async move { x.sso_demote(t, a).await }).await;
	assert!(!moved, "the last Owner is not demoted by a group");
	assert_eq!(w.owners(t).await, 1);
}

#[db_test(migrator = "crate::db::MIGRATOR")]
async fn the_database_refuses_a_commit_that_leaves_a_team_without_an_owner(db: PgPool) {
	let mut w = World::new(db).await;
	let p = w.pair().await;

	let mut tx = w.db.begin().await.unwrap();
	for user in [p.a, p.b] {
		sqlx::query("UPDATE team_members SET role_id = $3 WHERE team_id = $1 AND user_id = $2")
			.bind(p.team.0)
			.bind(user.0)
			.bind(MEMBER.0)
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	assert!(tx.commit().await.is_err(), "demoting both Owners");
	assert_eq!(w.owners(p.team).await, 2);

	let mut tx = w.db.begin().await.unwrap();
	sqlx::query("DELETE FROM team_members WHERE team_id = $1")
		.bind(p.team.0)
		.execute(&mut *tx)
		.await
		.unwrap();
	assert!(tx.commit().await.is_err(), "removing both Owners");

	sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND user_id = $2")
		.bind(p.team.0)
		.bind(p.a.0)
		.execute(&w.db)
		.await
		.unwrap();
	sqlx::query("DELETE FROM teams WHERE id = $1")
		.bind(p.team.0)
		.execute(&w.db)
		.await
		.expect("deleting a team takes its last Owner with it");
}
