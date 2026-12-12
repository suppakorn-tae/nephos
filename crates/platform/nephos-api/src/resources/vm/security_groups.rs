//! Validates and persists ordered VM security group attachments.

use std::collections::HashSet;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{SpecError, invalid};

pub(super) fn check_ids(ids: &[Uuid]) -> Result<(), SpecError> {
    if ids.len() > i16::MAX as usize + 1 {
        return Err(invalid(
            "too many security_group_ids",
            "send a shorter list",
        ));
    }
    if ids.iter().collect::<HashSet<_>>().len() != ids.len() {
        return Err(invalid(
            "duplicate security_group_ids",
            "send each security group ID once",
        ));
    }
    Ok(())
}

fn check_available(ids: &[Uuid], available: Vec<Uuid>) -> Result<(), SpecError> {
    if ids.len() != available.len() {
        return Err(invalid(
            "security_group_ids contains an unavailable security group",
            "choose existing security groups in this project",
        ));
    }
    Ok(())
}

pub(super) async fn validate(pool: &PgPool, project: Uuid, ids: &[Uuid]) -> Result<(), SpecError> {
    if ids.is_empty() {
        return Ok(());
    }
    let available = sqlx::query_scalar(
        "select g.id from security_groups g join resources r on r.id = g.id
         where r.project_id = $1 and r.deleting_at is null and g.id = any($2)",
    )
    .bind(project)
    .bind(ids)
    .fetch_all(pool)
    .await?;
    check_available(ids, available)
}

pub(super) async fn sync(conn: &mut PgConnection, vm: Uuid, ids: &[Uuid]) -> Result<(), SpecError> {
    if !ids.is_empty() {
        // Lock validated targets through commit. NOWAIT lets a caller retry
        // if a concurrent operation already holds a target resource lock.
        let available = sqlx::query_scalar(
            "select g.id from resources owner
             join resources r on r.project_id = owner.project_id
             join security_groups g on g.id = r.id
             where owner.id = $1 and r.deleting_at is null and g.id = any($2)
             order by g.id for share of r nowait",
        )
        .bind(vm)
        .bind(ids)
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| {
            if err
                .as_database_error()
                .and_then(|err| err.code())
                .as_deref()
                == Some("55P03")
            {
                SpecError::Conflict("a security group is busy; retry the change")
            } else {
                err.into()
            }
        })?;
        check_available(ids, available)?;
    }

    sqlx::query("delete from vm_security_groups where vm_id = $1 and security_group_id <> all($2)")
        .bind(vm)
        .bind(ids)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "insert into vm_security_groups (vm_id, security_group_id, position)
         select $1, id, (ordinal - 1)::smallint
         from unnest($2::uuid[]) with ordinality as desired(id, ordinal)
         on conflict (vm_id, security_group_id) do update set position = excluded.position
         where vm_security_groups.position <> excluded.position",
    )
    .bind(vm)
    .bind(ids)
    .execute(conn)
    .await?;
    Ok(())
}
