//! Roles a team defines for itself, next to the built-in ones: create, rename, change what
//! they allow, delete. Nobody gives a role more than they hold themselves, and permissions
//! are read from the database on every request, so an edit reaches its members at once.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::audit::{self, Diff, Target};
use crate::auth::permission::{Action, Resource, authorize, describe};
use crate::db::{is_reference_violation, is_unique_violation};
use crate::error::{AppResult, ServerError};
use crate::ids::{RoleId, TeamId, UserId};

const MAX_NAME_LEN: usize = 30;
const NAME_INDEX: &str = "roles_team_lower_name";

/// One permission, as the API names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Grant {
	pub action: String,
	pub resource: String,
}

/// A permission a role may hold, with what it means in words.
#[derive(Debug, Clone, Serialize)]
pub struct Grantable {
	pub action: String,
	pub resource: String,
	pub label: String,
}

/// A role with what it allows and how many of the team's members hold it.
#[derive(Debug, Clone)]
pub struct RoleDetail {
	pub id: RoleId,
	pub team_id: Option<TeamId>,
	pub name: String,
	pub permissions: Vec<Grant>,
	pub members: i64,
}

impl RoleDetail {
	pub fn is_builtin(&self) -> bool {
		self.team_id.is_none()
	}
}

/// What a person sends to make or change a role.
#[derive(Debug, Deserialize)]
pub struct RoleInput {
	pub name: String,
	pub permissions: Vec<Grant>,
}

struct Resolved {
	id: i64,
	grant: Grant,
}

/// Every permission a role may hold: all of them but `create team`, which is the instance
/// administrator's to use and no team's to hand out.
pub async fn grantable(db: &PgPool) -> AppResult<Vec<Grantable>> {
	let rows = sqlx::query!("SELECT action, resource FROM permissions ORDER BY id")
		.fetch_all(db)
		.await?;
	Ok(rows
		.into_iter()
		.filter_map(|r| {
			let (action, resource) = (Action::parse(&r.action)?, Resource::parse(&r.resource)?);
			(!is_team_creation(action, resource)).then(|| Grantable {
				label: describe(action, resource),
				action: r.action,
				resource: r.resource,
			})
		})
		.collect())
}

fn is_team_creation(action: Action, resource: Resource) -> bool {
	action == Action::Create && resource == Resource::Team
}

/// The team's roles, built-in ones first, with permissions and member counts; needs
/// `read role`.
pub async fn list(db: &PgPool, user: UserId, team: TeamId) -> AppResult<Vec<RoleDetail>> {
	authorize(db, user, team, Action::Read, Resource::Role).await?;
	Ok(details(db, team, None).await?)
}

async fn details(
	db: &PgPool,
	team: TeamId,
	only: Option<RoleId>,
) -> Result<Vec<RoleDetail>, sqlx::Error> {
	let roles = sqlx::query!(
		r#"
			SELECT r.id AS "id: RoleId", r.team_id AS "team_id?: TeamId", r.name,
				(SELECT COUNT(*) FROM team_members m WHERE m.role_id = r.id AND m.team_id = $1)
					AS "members!"
			FROM roles r
			WHERE (r.team_id IS NULL OR r.team_id = $1) AND ($2::BIGINT IS NULL OR r.id = $2)
			ORDER BY r.team_id IS NOT NULL, r.id
		"#,
		team as TeamId,
		only as Option<RoleId>
	)
	.fetch_all(db)
	.await?;
	let ids: Vec<i64> = roles.iter().map(|r| r.id.0).collect();
	let perms = sqlx::query!(
		r#"
			SELECT rp.role_id, p.action, p.resource
			FROM role_permissions rp JOIN permissions p ON p.id = rp.permission_id
			WHERE rp.role_id = ANY($1)
			ORDER BY p.id
		"#,
		&ids
	)
	.fetch_all(db)
	.await?;
	let mut by_role: HashMap<i64, Vec<Grant>> = HashMap::new();
	for p in perms {
		by_role.entry(p.role_id).or_default().push(Grant {
			action: p.action,
			resource: p.resource,
		});
	}
	Ok(roles
		.into_iter()
		.map(|r| RoleDetail {
			permissions: by_role.remove(&r.id.0).unwrap_or_default(),
			id: r.id,
			team_id: r.team_id,
			name: r.name,
			members: r.members,
		})
		.collect())
}

fn clean_name(raw: &str) -> AppResult<String> {
	let name = raw.trim();
	if name.is_empty() || name.chars().count() > MAX_NAME_LEN || name.chars().any(char::is_control)
	{
		return Err(ServerError::Validation(format!(
			"A role's name is 1 to {MAX_NAME_LEN} characters."
		)));
	}
	Ok(name.to_owned())
}

/// The permissions in `wanted` as database rows, refusing unknown ones, `create team`, an
/// empty list, and anything `user` does not hold in `team` themselves.
async fn resolve(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	wanted: &[Grant],
) -> AppResult<Vec<Resolved>> {
	let all = sqlx::query!("SELECT id, action, resource FROM permissions")
		.fetch_all(db)
		.await?;
	let known: HashMap<(&str, &str), i64> = all
		.iter()
		.map(|p| ((p.action.as_str(), p.resource.as_str()), p.id))
		.collect();

	let mut out = Vec::new();
	let mut seen = HashSet::new();
	for grant in wanted {
		let id = known
			.get(&(grant.action.as_str(), grant.resource.as_str()))
			.ok_or_else(|| {
				ServerError::Validation(format!(
					"No such permission: {} {}.",
					grant.action, grant.resource
				))
			})?;
		if grant.action == Action::Create.as_str() && grant.resource == Resource::Team.as_str() {
			return Err(ServerError::Validation(
				"A role can't include create team: only the instance administrator creates teams."
					.to_owned(),
			));
		}
		if seen.insert(*id) {
			out.push(Resolved {
				id: *id,
				grant: grant.clone(),
			});
		}
	}
	if out.is_empty() {
		return Err(ServerError::Validation(
			"Pick at least one permission.".to_owned(),
		));
	}

	let held: HashSet<i64> = sqlx::query_scalar!(
		r#"
			SELECT rp.permission_id
			FROM team_members tm JOIN role_permissions rp ON rp.role_id = tm.role_id
			WHERE tm.team_id = $1 AND tm.user_id = $2
		"#,
		team as TeamId,
		user as UserId
	)
	.fetch_all(db)
	.await?
	.into_iter()
	.collect();
	let over: Vec<String> = out
		.iter()
		.filter(|r| !held.contains(&r.id))
		.map(|r| format!("{} {}", r.grant.action, r.grant.resource))
		.collect();
	if !over.is_empty() {
		return Err(ServerError::CannotGrant(format!(
			"You can't give a role permissions you don't hold yourself: {}.",
			over.join(", ")
		)));
	}
	Ok(out)
}

/// The id is a team role of `team`; a built-in role is refused, another team's is not found.
async fn ensure_team_role(db: &PgPool, team: TeamId, role: RoleId) -> AppResult<()> {
	let owner = sqlx::query_scalar!(
		r#"SELECT team_id AS "team_id?: TeamId" FROM roles WHERE id = $1"#,
		role as RoleId
	)
	.fetch_optional(db)
	.await?;
	match owner {
		Some(None) => Err(ServerError::Conflict(
			"Built-in roles can't be changed or deleted.".to_owned(),
		)),
		Some(Some(t)) if t == team => Ok(()),
		_ => Err(ServerError::NotFound),
	}
}

/// Refuses a name a built-in role has, in any letter case.
async fn ensure_not_builtin_name(db: &PgPool, name: &str) -> AppResult<()> {
	let taken = sqlx::query_scalar!(
		r#"SELECT EXISTS (SELECT 1 FROM roles WHERE team_id IS NULL AND lower(name) = lower($1)) AS "exists!""#,
		name
	)
	.fetch_one(db)
	.await?;
	if taken {
		return Err(ServerError::Conflict(format!(
			"{name} is the name of a built-in role."
		)));
	}
	Ok(())
}

fn name_taken(name: &str) -> ServerError {
	ServerError::Conflict(format!("This team already has a role called {name}."))
}

async fn write_permissions(
	tx: &mut sqlx::PgConnection,
	role: RoleId,
	perms: &[Resolved],
) -> Result<(), sqlx::Error> {
	let ids: Vec<i64> = perms.iter().map(|p| p.id).collect();
	sqlx::query!(
		"INSERT INTO role_permissions (role_id, permission_id) SELECT $1, UNNEST($2::BIGINT[])",
		role as RoleId,
		&ids
	)
	.execute(tx)
	.await?;
	Ok(())
}

fn names(perms: impl IntoIterator<Item = String>) -> Vec<String> {
	perms
		.into_iter()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect()
}

fn key(g: &Grant) -> String {
	format!("{} {}", g.action, g.resource)
}

/// Makes a role of the team's own; needs `create role`, and every permission in it must be
/// one the caller holds.
pub async fn create(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	input: RoleInput,
) -> AppResult<RoleDetail> {
	authorize(db, user, team, Action::Create, Resource::Role).await?;
	let name = clean_name(&input.name)?;
	ensure_not_builtin_name(db, &name).await?;
	let perms = resolve(db, user, team, &input.permissions).await?;

	let id = RoleId::generate();
	let mut tx = db.begin().await?;
	sqlx::query!(
		"INSERT INTO roles (id, team_id, name) VALUES ($1, $2, $3)",
		id as RoleId,
		team as TeamId,
		name
	)
	.execute(&mut *tx)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_INDEX) || is_unique_violation(&e, "roles_team_id_name_key")
		{
			name_taken(&name)
		} else {
			e.into()
		}
	})?;
	write_permissions(&mut tx, id, &perms).await?;
	tx.commit().await?;

	audit::log(
		db,
		user,
		team,
		"role.create",
		Target::new("role", id).named(name.clone()),
		Diff::new().set("permissions", names(perms.iter().map(|p| key(&p.grant)))),
	)
	.await;
	detail(db, team, id).await
}

async fn detail(db: &PgPool, team: TeamId, id: RoleId) -> AppResult<RoleDetail> {
	details(db, team, Some(id))
		.await?
		.into_iter()
		.next()
		.ok_or(ServerError::NotFound)
}

/// Renames a team role and sets what it allows; needs `update role`. Changing the
/// permissions also needs the caller to hold everything the role has now and everything it
/// is to have: nobody edits a role that can do more than they can. Takes effect at once for
/// everyone who holds the role.
pub async fn update(
	db: &PgPool,
	user: UserId,
	team: TeamId,
	role: RoleId,
	input: RoleInput,
) -> AppResult<RoleDetail> {
	authorize(db, user, team, Action::Update, Resource::Role).await?;
	ensure_team_role(db, team, role).await?;
	let name = clean_name(&input.name)?;
	ensure_not_builtin_name(db, &name).await?;
	let perms = resolve(db, user, team, &input.permissions).await?;

	let before = detail(db, team, role).await?;
	let old: BTreeSet<String> = before.permissions.iter().map(key).collect();
	let new: BTreeSet<String> = perms.iter().map(|p| key(&p.grant)).collect();
	if old != new && !super::role_within(db, user, team, role).await? {
		return Err(ServerError::CannotGrant(
			"You can't change a role that can do more than yours.".to_owned(),
		));
	}

	let mut tx = db.begin().await?;
	sqlx::query!(
		"UPDATE roles SET name = $1 WHERE id = $2",
		name,
		role as RoleId
	)
	.execute(&mut *tx)
	.await
	.map_err(|e| {
		if is_unique_violation(&e, NAME_INDEX) || is_unique_violation(&e, "roles_team_id_name_key")
		{
			name_taken(&name)
		} else {
			e.into()
		}
	})?;
	sqlx::query!(
		"DELETE FROM role_permissions WHERE role_id = $1",
		role as RoleId
	)
	.execute(&mut *tx)
	.await?;
	write_permissions(&mut tx, role, &perms).await?;
	tx.commit().await?;

	let mut diff = Diff::new().changed("name", before.name.clone(), name.clone());
	let added: Vec<String> = new.difference(&old).cloned().collect();
	let removed: Vec<String> = old.difference(&new).cloned().collect();
	if !added.is_empty() {
		diff = diff.set("added", added);
	}
	if !removed.is_empty() {
		diff = diff.set("removed", removed);
	}
	audit::log(
		db,
		user,
		team,
		"role.update",
		Target::new("role", role).named(name),
		diff,
	)
	.await;
	detail(db, team, role).await
}

/// Deletes a team role nobody holds; needs `delete role`. A role with members, open invites
/// or a single sign-on group mapping is refused, so no one loses access or an invite by it.
pub async fn delete(db: &PgPool, user: UserId, team: TeamId, role: RoleId) -> AppResult<()> {
	authorize(db, user, team, Action::Delete, Resource::Role).await?;
	ensure_team_role(db, team, role).await?;
	let current = detail(db, team, role).await?;

	if current.members > 0 {
		let n = current.members;
		return Err(ServerError::Conflict(if n == 1 {
			"1 member holds this role. Give them another role first.".to_owned()
		} else {
			format!("{n} members hold this role. Give them another role first.")
		}));
	}
	let refs = sqlx::query!(
		r#"
			SELECT
				(SELECT COUNT(*) FROM team_invites WHERE role_id = $1 AND team_id = $2) AS "invites!",
				(SELECT COUNT(*) FROM auth_providers
					WHERE team_id = $2 AND jsonb_path_exists(
						group_roles, '$[*] ? (@.role_id == $r)', jsonb_build_object('r', $1::BIGINT)
					)) AS "providers!"
		"#,
		role as RoleId,
		team as TeamId
	)
	.fetch_one(db)
	.await?;
	if refs.invites > 0 {
		return Err(ServerError::Conflict(format!(
			"{} open invite(s) use this role. Revoke them first.",
			refs.invites
		)));
	}
	if refs.providers > 0 {
		return Err(ServerError::Conflict(
			"A sign-in provider maps a group to this role. Remove the mapping first.".to_owned(),
		));
	}

	sqlx::query!("DELETE FROM roles WHERE id = $1", role as RoleId)
		.execute(db)
		.await
		.map_err(|e| {
			if is_reference_violation(&e) {
				ServerError::Conflict("A member was just given this role.".to_owned())
			} else {
				e.into()
			}
		})?;
	audit::log(
		db,
		user,
		team,
		"role.delete",
		Target::new("role", role).named(current.name),
		Diff::new(),
	)
	.await;
	Ok(())
}

#[cfg(test)]
mod tests;
