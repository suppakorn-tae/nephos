//! Projects and their members (PRJ-05, PRJ-06, ACC-01, ACC-05).
//!
//! Repository functions for the `projects` and `project_members` tables:
//! create, list, get, rename and soft-delete projects, and add, remove and
//! re-role members. Every project keeps at least one Owner: the creator
//! becomes Owner (PRJ-06), and removing or demoting the last Owner is
//! refused (ACC-01).
//!
//! All functions take `&PgPool` so callers can run them inside their own
//! transactions; the functions that need atomicity begin one themselves.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use thiserror::Error;

/// The prefix of a generated project name (Oracle-style: a short random
/// suffix makes collisions unlikely, and `create_project` retries on them).
const GENERATED_NAME_PREFIX: &str = "project";
/// How many times `create_project` retries a generated name before giving up.
const GENERATED_NAME_RETRIES: usize = 5;

/// A project, as stored in the `projects` table.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Project {
    /// Permanent id (UUIDv7, AD-09).
    pub id: Uuid,
    /// Unique name, following the `projects` table check constraint: 1 to 30
    /// characters, starting and ending with a lower-case letter or digit,
    /// the middle may also contain dashes.
    pub name: String,
    /// Optional description.
    pub description: Option<String>,
    /// Who created the project (PRJ-06: they become its Owner).
    pub created_by: Uuid,
    /// When the project was created, in UTC.
    pub created_at: OffsetDateTime,
    /// Set when the project has been deleted; the cascade of its resources
    /// lands with issue #36. `None` means the project is active.
    pub deleting_at: Option<OffsetDateTime>,
}

/// A member of a project, as the API returns it.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MemberView {
    /// The member's user id.
    pub user_id: Uuid,
    /// The member's username.
    pub username: String,
    /// Their role: `owner`, `member` or `viewer`.
    pub role: String,
}

/// Why a project or member operation did not happen.
#[derive(Debug, Error)]
pub enum Error {
    /// The database refused the query.
    #[error("database: {0}")]
    Sql(#[from] sqlx::Error),
    /// No project has this id.
    #[error("no project has this id")]
    NotFound,
    /// The project name breaks the naming rule.
    #[error(
        "a project name is 1-30 characters: a lower-case letter or digit, \
         then lower-case letters, digits or dashes, ending with a letter or digit"
    )]
    InvalidName,
    /// The project name is already taken.
    #[error("the project name {0:?} is already taken")]
    NameTaken(String),
    /// The user is already a member of the project.
    #[error("user {0} is already a member of the project")]
    MemberExists(Uuid),
    /// ACC-01: every project keeps at least one Owner.
    #[error("the last Owner cannot leave the project")]
    LastOwner,
}

/// `Result` with the project error attached.
pub type Result<T> = std::result::Result<T, Error>;

/// The columns every project query selects.
macro_rules! project_fields {
    () => {
        "p.id, p.name, p.description, p.created_by, p.created_at, p.deleting_at"
    };
}

/// One project by id, or `None`. A soft-deleted project still returns a row;
/// callers that must treat it as gone check `deleting_at`.
pub async fn get<'e>(executor: impl sqlx::PgExecutor<'e>, id: Uuid) -> Result<Option<Project>> {
    let sql = concat!(
        "select ",
        project_fields!(),
        " from projects p where p.id = $1"
    );
    let project = sqlx::query_as::<_, Project>(sql)
        .bind(id)
        .fetch_optional(executor)
        .await?;
    Ok(project)
}

/// One project by id; a missing row is [`Error::NotFound`].
pub async fn get_project(pool: &PgPool, id: Uuid) -> Result<Project> {
    get(pool, id).await?.ok_or(Error::NotFound)
}

/// Every active project (`deleting_at is null`), ordered by name.
pub async fn list_projects(pool: &PgPool) -> Result<Vec<Project>> {
    let sql = concat!(
        "select ",
        project_fields!(),
        " from projects p \
         where p.deleting_at is null order by p.name"
    );
    let projects = sqlx::query_as::<_, Project>(sql).fetch_all(pool).await?;
    Ok(projects)
}

/// Every active project `user_id` is a member of, ordered by name.
pub async fn list_projects_for_user(pool: &PgPool, user_id: Uuid) -> Result<Vec<Project>> {
    let sql = concat!(
        "select ",
        project_fields!(),
        " from projects p \
         where p.deleting_at is null \
           and exists ( \
             select 1 from project_members m \
             where m.project_id = p.id and m.user_id = $1 \
           ) \
         order by p.name"
    );
    let projects = sqlx::query_as::<_, Project>(sql)
        .bind(user_id)
        .fetch_all(pool)
        .await?;
    Ok(projects)
}

/// The name rule of the `projects` table, checked in Rust.
fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 30 {
        return false;
    }
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    if !ok(first) || !ok(last) {
        return false;
    }
    // A one-character name has no middle; a two-character name's middle is
    // empty, so only check the middle when there is one.
    if bytes.len() > 2 {
        bytes[1..bytes.len() - 1]
            .iter()
            .all(|b| ok(*b) || *b == b'-')
    } else {
        true
    }
}

/// An Oracle-style generated name: `project-` followed by hex from the
/// random part of a UUIDv7. The first 12 hex chars of a v7 UUID are the
/// timestamp, so they are skipped so rapid calls still differ. Always valid
/// Always valid per the `projects` table check constraint (24 characters).
fn generate_name() -> String {
    let mut hex = Uuid::now_v7().to_string();
    hex.retain(|c| c != '-');
    format!("{GENERATED_NAME_PREFIX}-{}", &hex[13..29])
}

/// Creates a project and makes `created_by` its Owner (PRJ-06).
///
/// When `name` is empty, an Oracle-style name is generated and retried until
/// it is unique. The insert and the membership row run in one transaction, so
/// a failure leaves neither behind.
pub async fn create_project(
    pool: &PgPool,
    name: &str,
    description: Option<&str>,
    created_by: Uuid,
) -> Result<Project> {
    let generated = name.is_empty();
    let mut name = if generated {
        generate_name()
    } else {
        name.to_owned()
    };
    valid_name(&name).then_some(()).ok_or(Error::InvalidName)?;

    let mut attempt = 0usize;
    loop {
        attempt += 1;
        if generated {
            // A fresh name for every attempt: collisions are unlikely but
            // possible, and the name rule keeps them short.
            name = generate_name();
        }
        let mut tx = pool.begin().await?;
        let project = match sqlx::query_as::<_, Project>(
            "insert into projects (name, description, created_by) \
             values ($1, $2, $3) \
             returning id, name, description, created_by, created_at, deleting_at",
        )
        .bind(&name)
        .bind(description)
        .bind(created_by)
        .fetch_one(&mut *tx)
        .await
        {
            Ok(project) => project,
            Err(sqlx::Error::Database(error))
                if error.constraint() == Some("projects_name_key") =>
            {
                if generated && attempt < GENERATED_NAME_RETRIES {
                    continue;
                }
                return Err(Error::NameTaken(name));
            }
            Err(error) => return Err(error.into()),
        };

        // The creator becomes the project's first Owner.
        sqlx::query(
            "insert into project_members (project_id, user_id, role, added_by) \
             values ($1, $2, 'owner'::project_role, $3)",
        )
        .bind(project.id)
        .bind(created_by)
        .bind(created_by)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        return Ok(project);
    }
}

/// Renames a project and/or changes its description. Only the fields given
/// change; a name that breaks the naming rule or is already taken is refused.
pub async fn update_project(
    pool: &PgPool,
    id: Uuid,
    name: Option<&str>,
    description: Option<&str>,
) -> Result<Project> {
    let mut tx = pool.begin().await?;
    if let Some(name) = name {
        if name.is_empty() {
            return Err(Error::InvalidName);
        }
        valid_name(name).then_some(()).ok_or(Error::InvalidName)?;
        match sqlx::query("update projects set name = $1 where id = $2")
            .bind(name)
            .bind(id)
            .execute(&mut *tx)
            .await
        {
            Ok(_) => {}
            Err(sqlx::Error::Database(error))
                if error.constraint() == Some("projects_name_key") =>
            {
                return Err(Error::NameTaken(name.to_owned()));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(description) = description {
        sqlx::query("update projects set description = $1 where id = $2")
            .bind(description)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    let project = get(&mut *tx, id).await?.ok_or(Error::NotFound)?;
    tx.commit().await?;
    Ok(project)
}

/// Marks the project as deleting (`deleting_at = now()`). The cascade that
/// removes its resources lands with issue #36. Idempotent: deleting an already
/// deleting project succeeds.
pub async fn delete_project(pool: &PgPool, id: Uuid) -> Result<()> {
    get_project(pool, id).await?; // nothing to delete is a clear error
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Adds `user_id` to the project with `role`, recorded as added by
/// `added_by`. Refuses when the user is already a member.
pub async fn add_member(
    pool: &PgPool,
    project_id: Uuid,
    user_id: Uuid,
    role: &str,
    added_by: Uuid,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    // The target user must exist.
    let present: (bool,) = sqlx::query_as("select exists (select 1 from users where id = $1)")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
    if !present.0 {
        return Err(Error::NotFound);
    }
    let already: (bool,) = sqlx::query_as(
        "select exists (select 1 from project_members where project_id = $1 and user_id = $2)",
    )
    .bind(project_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if already.0 {
        return Err(Error::MemberExists(user_id));
    }
    sqlx::query(
        "insert into project_members (project_id, user_id, role, added_by) \
         values ($1, $2, $3::project_role, $4)",
    )
    .bind(project_id)
    .bind(user_id)
    .bind(role)
    .bind(added_by)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Removes `user_id` from the project. Refuses when they are the last Owner.
pub async fn remove_member(pool: &PgPool, project_id: Uuid, user_id: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    let role: Option<(String,)> = sqlx::query_as(
        "select m.role::text from project_members m \
         where m.project_id = $1 and m.user_id = $2",
    )
    .bind(project_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((role,)) = role else {
        return Err(Error::NotFound);
    };
    if role == "owner" {
        let owners: i64 = sqlx::query_scalar(
            "select count(*) from project_members \
             where project_id = $1 and role = 'owner'::project_role",
        )
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await?;
        if owners == 1 {
            return Err(Error::LastOwner);
        }
    }
    sqlx::query("delete from project_members where project_id = $1 and user_id = $2")
        .bind(project_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Changes `user_id`'s role in the project. Refuses when they are the last
/// Owner and the new role is not Owner.
pub async fn change_member_role(
    pool: &PgPool,
    project_id: Uuid,
    user_id: Uuid,
    role: &str,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let current: Option<(String,)> = sqlx::query_as(
        "select m.role::text from project_members m \
         where m.project_id = $1 and m.user_id = $2",
    )
    .bind(project_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((current,)) = current else {
        return Err(Error::NotFound);
    };
    if current != role && current == "owner" && role != "owner" {
        let owners: i64 = sqlx::query_scalar(
            "select count(*) from project_members \
             where project_id = $1 and role = 'owner'::project_role",
        )
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await?;
        if owners == 1 {
            return Err(Error::LastOwner);
        }
    }
    sqlx::query(
        "update project_members set role = $3::project_role \
         where project_id = $1 and user_id = $2",
    )
    .bind(project_id)
    .bind(user_id)
    .bind(role)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Every member of the project, ordered by username.
pub async fn list_members(pool: &PgPool, project_id: Uuid) -> Result<Vec<MemberView>> {
    let sql = "select u.id as user_id, u.username, m.role::text as role \
               from project_members m \
               join users u on u.id = m.user_id \
               where m.project_id = $1 \
               order by u.username";
    let members = sqlx::query_as::<_, MemberView>(sql)
        .bind(project_id)
        .fetch_all(pool)
        .await?;
    Ok(members)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, TestDatabase};

    const HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHRzb21lc2FsdA$9pXZ0m9K2q3r3H0hH1n2cQ3v0kZ1n3o5Q7s9u1w3y5A8";

    async fn fresh() -> Option<(TestDatabase, Database)> {
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url()).await.ok()?;
        Some((test, db))
    }

    async fn new_user(db: &Database, username: &str, is_admin: bool) -> crate::users::User {
        crate::users::create(
            db.pool(),
            None,
            &crate::users::NewUser {
                username: username.to_owned(),
                first_name: "First".to_owned(),
                last_name: "Last".to_owned(),
                email: None,
                is_admin,
                password_hash: Some(HASH.to_owned()),
                must_change: false,
            },
        )
        .await
        .expect("create user")
    }

    async fn make_project(db: &Database, owner: &crate::users::User, name: &str) -> Project {
        create_project(db.pool(), name, Some("a description"), owner.id)
            .await
            .expect("create project")
    }

    #[test]
    fn names_follow_the_schema_rule() {
        for valid in [
            "a",
            "ab",
            "project-1",
            "a-b-c",
            "012345678901234567890123456789",
        ] {
            assert!(valid_name(valid), "{valid:?} should be valid");
        }
        for invalid in [
            "",
            "-a",
            "a-",
            "A",
            "project_1",
            "a b",
            "1234567890123456789012345678901",
        ] {
            assert!(!valid_name(invalid), "{invalid:?} should be invalid");
        }
    }

    #[test]
    fn generated_names_follow_the_schema_rule() {
        for _ in 0..10 {
            let name = generate_name();
            assert!(valid_name(&name), "{name} should be valid");
            assert!(name.starts_with("project-"));
        }
    }

    #[tokio::test]
    async fn create_project_makes_creator_the_owner() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = new_user(&db, "tae", false).await;
        let project = create_project(db.pool(), "demo", None, user.id)
            .await
            .expect("create project");
        assert_eq!(project.name, "demo");
        assert_eq!(project.created_by, user.id);
        assert!(project.deleting_at.is_none());

        let members = list_members(db.pool(), project.id)
            .await
            .expect("list members");
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].user_id, user.id);
        assert_eq!(members[0].role, "owner");
    }

    #[tokio::test]
    async fn empty_name_is_generated() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = new_user(&db, "tae", false).await;
        let project = create_project(db.pool(), "", None, user.id)
            .await
            .expect("create project");
        assert!(valid_name(&project.name));
        assert!(!project.name.is_empty());

        // Two generated names do not collide.
        let other = create_project(db.pool(), "", None, user.id)
            .await
            .expect("create project");
        assert_ne!(project.name, other.name);
    }

    #[tokio::test]
    async fn invalid_and_taken_names_are_refused() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = new_user(&db, "tae", false).await;
        create_project(db.pool(), "demo", None, user.id)
            .await
            .expect("create project");

        assert!(matches!(
            create_project(db.pool(), "Demo", None, user.id).await,
            Err(Error::InvalidName)
        ));
        assert!(matches!(
            create_project(db.pool(), "demo", None, user.id).await,
            Err(Error::NameTaken(_))
        ));
    }

    #[tokio::test]
    async fn list_and_get_projects() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = new_user(&db, "tae", false).await;
        let first = make_project(&db, &user, "alpha").await;
        let _second = make_project(&db, &user, "beta").await;

        let list = list_projects(db.pool()).await.expect("list");
        let names: Vec<String> = list.iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, vec!["alpha".to_owned(), "beta".to_owned()]);

        let found = get_project(db.pool(), first.id).await.expect("get");
        assert_eq!(found.id, first.id);
        assert_eq!(found.description.as_deref(), Some("a description"));
        assert!(
            get(db.pool(), Uuid::now_v7())
                .await
                .expect("get missing")
                .is_none()
        );
    }

    #[tokio::test]
    async fn update_project_renames() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = new_user(&db, "tae", false).await;
        let project = make_project(&db, &user, "alpha").await;

        let renamed = update_project(db.pool(), project.id, Some("beta"), None)
            .await
            .expect("rename");
        assert_eq!(renamed.name, "beta");

        // An empty name, an illegal name and a taken name are all refused.
        assert!(matches!(
            update_project(db.pool(), project.id, Some(""), None).await,
            Err(Error::InvalidName)
        ));
        assert!(matches!(
            update_project(db.pool(), project.id, Some("Demo"), None).await,
            Err(Error::InvalidName)
        ));
        make_project(&db, &user, "gamma").await;
        assert!(matches!(
            update_project(db.pool(), project.id, Some("gamma"), None).await,
            Err(Error::NameTaken(_))
        ));

        // A missing project is not found.
        assert!(matches!(
            update_project(db.pool(), Uuid::now_v7(), Some("nope"), None).await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn delete_project_marks_deleting_at() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let user = new_user(&db, "tae", false).await;
        let project = make_project(&db, &user, "demo").await;

        delete_project(db.pool(), project.id).await.expect("delete");
        let soft = get(db.pool(), project.id).await.expect("get").expect("row");
        assert!(soft.deleting_at.is_some());

        // Idempotent: deleting again succeeds.
        delete_project(db.pool(), project.id)
            .await
            .expect("delete again");
        assert!(matches!(
            delete_project(db.pool(), Uuid::now_v7()).await,
            Err(Error::NotFound)
        ));
    }

    #[tokio::test]
    async fn members_add_change_remove() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let owner = new_user(&db, "owner", false).await;
        let member = new_user(&db, "member", false).await;
        let _viewer = new_user(&db, "viewer", false).await;
        let project = make_project(&db, &owner, "demo").await;

        add_member(db.pool(), project.id, member.id, "member", owner.id)
            .await
            .expect("add member");
        let members = list_members(db.pool(), project.id)
            .await
            .expect("list members");
        assert_eq!(members.len(), 2);
        let roles: Vec<String> = members.iter().map(|m| m.role.clone()).collect();
        assert!(roles.contains(&"owner".to_owned()));
        assert!(roles.contains(&"member".to_owned()));

        // Changing role works.
        change_member_role(db.pool(), project.id, member.id, "viewer")
            .await
            .expect("change role");
        let mut roles: Vec<String> = list_members(db.pool(), project.id)
            .await
            .expect("list members")
            .into_iter()
            .map(|m| m.role)
            .collect();
        roles.sort();
        assert_eq!(roles, vec!["owner".to_owned(), "viewer".to_owned()]);

        // Unknown users and unknown memberships are not found.
        assert!(matches!(
            add_member(db.pool(), project.id, Uuid::now_v7(), "member", owner.id).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            remove_member(db.pool(), project.id, Uuid::now_v7()).await,
            Err(Error::NotFound)
        ));
        assert!(matches!(
            change_member_role(db.pool(), project.id, Uuid::now_v7(), "owner").await,
            Err(Error::NotFound)
        ));

        // Adding an existing member is refused.
        assert!(matches!(
            add_member(db.pool(), project.id, member.id, "viewer", owner.id).await,
            Err(Error::MemberExists(_))
        ));

        remove_member(db.pool(), project.id, member.id)
            .await
            .expect("remove member");
        assert_eq!(
            list_members(db.pool(), project.id)
                .await
                .expect("list members")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn the_last_owner_cannot_leave_or_be_demoted() {
        let Some((_test, db)) = fresh().await else {
            return;
        };
        let owner = new_user(&db, "owner", false).await;
        let member = new_user(&db, "member", false).await;
        let project = make_project(&db, &owner, "demo").await;
        add_member(db.pool(), project.id, member.id, "member", owner.id)
            .await
            .expect("add member");

        // Demoting the last Owner is refused.
        assert!(matches!(
            change_member_role(db.pool(), project.id, owner.id, "member").await,
            Err(Error::LastOwner)
        ));
        // Removing the last Owner is refused.
        assert!(matches!(
            remove_member(db.pool(), project.id, owner.id).await,
            Err(Error::LastOwner)
        ));

        // With a second Owner, both changes go through.
        add_member(db.pool(), project.id, member.id, "owner", owner.id)
            .await
            .expect_err("member exists");
        let owner2 = new_user(&db, "owner2", false).await;
        add_member(db.pool(), project.id, owner2.id, "owner", owner.id)
            .await
            .expect("add second owner");
        change_member_role(db.pool(), project.id, owner.id, "member")
            .await
            .expect("demote first owner");
        // Removing a non-owner member is fine.
        remove_member(db.pool(), project.id, member.id)
            .await
            .expect("remove member");
        // But removing the last Owner is refused.
        assert!(matches!(
            remove_member(db.pool(), project.id, owner2.id).await,
            Err(Error::LastOwner)
        ));
    }
}
