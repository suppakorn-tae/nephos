//! Transactional writes to projects and their membership.

use sqlx::PgConnection;

use super::{Error, PgPool, Project, Result, Uuid, get, get_project, valid_name};

/// Locks the project for a resource write in the caller's transaction.
///
/// Take this lock before any resource row lock. It is shared by concurrent
/// resource writes and conflicts with updates to the project's deletion marker.
pub async fn lock_for_resource_write(conn: &mut PgConnection, id: Uuid) -> Result<()> {
    let deleting =
        sqlx::query_scalar("select deleting_at is not null from projects where id = $1 for share")
            .bind(id)
            .fetch_optional(conn)
            .await?;
    require_active(deleting)
}

async fn lock_for_project_update(conn: &mut PgConnection, id: Uuid) -> Result<()> {
    // A rename needs a write lock. Take it up front to avoid competing
    // upgrades and to serialize membership changes with the last-owner check.
    let deleting = sqlx::query_scalar(
        "select deleting_at is not null from projects where id = $1 for no key update",
    )
    .bind(id)
    .fetch_optional(conn)
    .await?;
    require_active(deleting)
}

fn require_active(deleting: Option<bool>) -> Result<()> {
    match deleting {
        Some(false) => Ok(()),
        Some(true) => Err(Error::Deleting),
        None => Err(Error::NotFound),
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
    lock_for_project_update(&mut tx, id).await?;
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

/// Marks the project as deleting and records when deletion first started.
/// Repeated deletes succeed and keep the original `deleting_at` timestamp.
/// The cascade that removes its resources lands with issue #36.
pub async fn delete_project(pool: &PgPool, id: Uuid) -> Result<()> {
    get_project(pool, id).await?; // nothing to delete is a clear error
    sqlx::query("update projects set deleting_at = coalesce(deleting_at, now()) where id = $1")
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
    lock_for_project_update(&mut tx, project_id).await?;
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
    lock_for_project_update(&mut tx, project_id).await?;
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
    lock_for_project_update(&mut tx, project_id).await?;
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
