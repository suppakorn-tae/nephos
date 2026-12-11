//! Projects and their members (PRJ-05, PRJ-06, ACC-01, ACC-05).
//!
//! Repository functions for the `projects` and `project_members` tables:
//! create, list, get, rename and soft-delete projects, and add, remove and
//! re-role members. Every project keeps at least one Owner: the creator
//! becomes Owner (PRJ-06), and removing or demoting the last Owner is
//! refused (ACC-01).
//!
//! Public mutations own their transaction. Resource writers can lock an
//! active project in their existing transaction.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

use thiserror::Error;

mod mutations;

pub use mutations::{
    add_member, change_member_role, delete_project, lock_for_resource_write, remove_member,
    update_project,
};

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
    /// Project teardown has started.
    #[error("the project is being deleted")]
    Deleting,
    /// The project name breaks the naming rule.
    #[error(
        "a project name is 1-30 characters: a lower-case letter or digit, \
         then lower-case letters, digits or dashes, ending with a letter or digit"
    )]
    InvalidName,
    /// The project name is already taken.
    #[error("the project name {0:?} is already taken")]
    NameTaken(String),
    /// The creator already has the maximum number of live projects.
    #[error("you can create at most {0} projects")]
    ProjectLimit(u32),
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
             select 1 from project_effective_members e \
             where e.project_id = p.id and e.user_id = $1 \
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
/// it is unique. The project, owner membership and any default quota are
/// written in one transaction. With `Some(limit)`, the creator's live projects
/// are counted under a lock on their user row; a full count is refused with
/// [`Error::ProjectLimit`].
pub async fn create_project(
    pool: &PgPool,
    name: &str,
    description: Option<&str>,
    created_by: Uuid,
    limit: Option<u32>,
) -> Result<Project> {
    let generated = name.is_empty();
    let mut name = if generated {
        generate_name()
    } else {
        name.to_owned()
    };
    valid_name(&name).then_some(()).ok_or(Error::InvalidName)?;
    let quota = crate::settings::read_default_project_quota(pool).await?;

    let mut attempt = 0usize;
    loop {
        attempt += 1;
        if generated {
            // A fresh name for every attempt: collisions are unlikely but
            // possible, and the name rule keeps them short.
            name = generate_name();
        }
        let mut tx = pool.begin().await?;
        if let Some(limit) = limit {
            // Serialises one user's creates; the lock lasts until commit.
            sqlx::query("select 1 from users where id = $1 for update")
                .bind(created_by)
                .execute(&mut *tx)
                .await?;
            let live: i64 = sqlx::query_scalar(
                "select count(*) from projects where created_by = $1 and deleting_at is null",
            )
            .bind(created_by)
            .fetch_one(&mut *tx)
            .await?;
            if live >= i64::from(limit) {
                return Err(Error::ProjectLimit(limit));
            }
        }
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

        if !quota.is_unlimited() {
            sqlx::query(
                "insert into project_quotas (project_id, max_vcpu, max_memory_mib, max_disk_gib,
                    max_pseudo_public_ips, max_vpcs, max_subnets_per_vpc, updated_by)
                 values ($1, $2, $3, $4, $5, $6, $7, $8)",
            )
            .bind(project.id)
            .bind(quota.max_vcpu)
            .bind(quota.max_memory_mib)
            .bind(quota.max_disk_gib)
            .bind(quota.max_pseudo_public_ips)
            .bind(quota.max_vpcs)
            .bind(quota.max_subnets_per_vpc)
            .bind(created_by)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        return Ok(project);
    }
}

/// Every member of the project, ordered by username.
pub async fn list_members(pool: &PgPool, project_id: Uuid) -> Result<Vec<MemberView>> {
    let sql = "select u.id as user_id, u.username, e.role::text as role \
               from project_effective_members e \
               join users u on u.id = e.user_id \
               where e.project_id = $1 \
               order by u.username";
    let members = sqlx::query_as::<_, MemberView>(sql)
        .bind(project_id)
        .fetch_all(pool)
        .await?;
    Ok(members)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod quota_tests {
    use super::*;
    use crate::{DEFAULT_PROJECT_QUOTA_KEY, Database, TestDatabase, set_setting};
    use serde_json::{Value, json};

    async fn fixture() -> Option<(TestDatabase, Database, Uuid)> {
        let test = TestDatabase::new().await.ok()?;
        let db = Database::connect(test.url())
            .await
            .expect("connect and migrate");
        let owner = sqlx::query_scalar(
            "insert into users (username, first_name, last_name)
             values ('owner', 'Test', 'Owner') returning id",
        )
        .fetch_one(db.pool())
        .await
        .expect("create owner");
        Some((test, db, owner))
    }

    async fn stored_quota(pool: &PgPool, id: Uuid) -> Option<Value> {
        sqlx::query_scalar(
            "select to_jsonb(project_quotas) - 'project_id' - 'updated_at'
             from project_quotas where project_id = $1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .expect("read stored quota")
    }

    #[tokio::test]
    async fn new_project_gets_the_default_quota_row() {
        let Some((_test, db, owner)) = fixture().await else {
            return;
        };
        let pool = db.pool();
        set_setting(
            pool,
            DEFAULT_PROJECT_QUOTA_KEY,
            r#"{"max_vcpu":0,"max_memory_mib":4294967296,"max_disk_gib":20,
                "max_pseudo_public_ips":3,"max_vpcs":2,"max_subnets_per_vpc":4}"#,
        )
        .await
        .expect("set initial default");
        let first = create_project(pool, "first", None, owner, None)
            .await
            .expect("create first");

        set_setting(pool, DEFAULT_PROJECT_QUOTA_KEY, r#"{"max_vpcs": 5}"#)
            .await
            .expect("replace default");
        let second = create_project(pool, "second", None, owner, None)
            .await
            .expect("create second");
        assert_eq!(
            stored_quota(pool, first.id).await,
            Some(
                json!({"max_vcpu":0,"max_memory_mib":4294967296_i64,"max_disk_gib":20,
                        "max_pseudo_public_ips":3,"max_vpcs":2,"max_subnets_per_vpc":4,
                        "updated_by":owner})
            )
        );
        assert_eq!(
            stored_quota(pool, second.id).await,
            Some(
                json!({"max_vcpu":null,"max_memory_mib":null,"max_disk_gib":null,
                        "max_pseudo_public_ips":null,"max_vpcs":5,"max_subnets_per_vpc":null,
                        "updated_by":owner})
            )
        );
    }

    #[tokio::test]
    async fn new_project_without_default_has_no_quota_row() {
        let Some((_test, db, owner)) = fixture().await else {
            return;
        };
        let project = create_project(db.pool(), "unlimited", None, owner, None)
            .await
            .expect("create project");
        assert_eq!(stored_quota(db.pool(), project.id).await, None);
    }
}
