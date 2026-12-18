//! Project delete through the providers: delete requests for the top-level resources, then the finalize job.

use std::time::Duration;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::Result;
use super::cascade::{cascade_in, lock_project};

mod backups;
mod images;
mod secrets;

/// The job type of the finalize job, one per project (`project-finalize:<id>`).
pub const FINALIZE_JOB: &str = "project-finalize";

/// How often the finalize job looks again while the project has resources.
pub const FINALIZE_EVERY: Duration = Duration::from_secs(15);

/// The finalize job's dedupe key for `project_id`.
pub fn finalize_key(project_id: Uuid) -> String {
    format!("{FINALIZE_JOB}:{project_id}")
}

/// The project a finalize job's dedupe key names.
pub fn finalize_project_id(dedupe_key: &str) -> Option<Uuid> {
    dedupe_key
        .strip_prefix(FINALIZE_JOB)?
        .strip_prefix(':')?
        .parse()
        .ok()
}

/// Marks every live top-level resource of the project as deleting and
/// enqueues its reconcile job with a `delete` operation, the same way
/// `DELETE /api/projects/{id}/{kind}/{resource_id}` does. The engine then
/// deletes children first through the providers (ARC-08). Idempotent:
/// resources already deleting keep their operation unless it failed.
///
/// Also queues the project's finalize job ([`finalize`]), which removes what
/// is left once no resource remains. Everything commits in one transaction.
pub async fn request_delete(pool: &PgPool, project_id: Uuid, actor: Uuid) -> Result<()> {
    let mut tx = pool.begin().await?;
    let top_level: Vec<Uuid> = if adoption_pending(&mut tx, project_id).await? {
        Vec::new()
    } else {
        sqlx::query_scalar(
            "select id from resources where project_id = $1 and parent_id is null order by id",
        )
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await?
    };
    for id in top_level {
        crate::reconcile::request_delete(&mut tx, id, Some(actor)).await?;
    }
    sqlx::query(
        "insert into jobs (job_type, dedupe_key, run_after)
         values ($1, $2, clock_timestamp() + $3)
         on conflict (dedupe_key) do nothing",
    )
    .bind(FINALIZE_JOB)
    .bind(finalize_key(project_id))
    .bind(FINALIZE_EVERY)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// What one finalize run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finalized {
    /// The project still has resources. Run again later.
    Waiting,
    /// The leftovers are gone (or there is nothing to finalize): the job ends.
    Done,
}

/// The final step of a project delete: requests deletion of unmarked
/// top-level resources while it waits, and runs the row cascade
/// ([`super::cascade_delete_project`]) once no resources remain. The same
/// transaction then deletes the `projects` row, so the project's name is free
/// again. A foreign key that still blocks that delete rolls everything back
/// and keeps the project, `Waiting`.
///
/// It also waits for the project's image builds: it queues the cleanup of each
/// one that is pending or still holds a template, source volume or VMID, and
/// cascades only after the image worker has reclaimed them.
///
/// It waits for the project's backup rows too: it queues the existing archive
/// reclaim job of each and cascades only after the backup provider has deleted
/// every archive and its row. The OAuth secrets of the project's Tailscale
/// connection are deleted in the same transaction as the project row.
///
/// The check, the cascade and the row delete share one transaction under the
/// project row lock, which also holds back a resource insert into the project,
/// so the cascade never removes a row whose provider has not torn it down. A
/// missing project, or one that is not deleting, is `Done` without changes.
/// Running it twice gives the same result (ARC-03).
pub async fn finalize(pool: &PgPool, project_id: Uuid) -> Result<Finalized> {
    let mut tx = pool.begin().await?;
    if lock_project(&mut tx, project_id).await? != Some(true) {
        tx.commit().await?;
        return Ok(Finalized::Done);
    }
    if adoption_pending(&mut tx, project_id).await? {
        tx.commit().await?;
        return Ok(Finalized::Waiting);
    }
    let remaining: bool =
        sqlx::query_scalar("select exists (select 1 from resources where project_id = $1)")
            .bind(project_id)
            .fetch_one(&mut *tx)
            .await?;
    if remaining {
        // An API delete can already hold a resource row. Skip it and try
        // that row next time.
        let leftovers: Vec<Uuid> = sqlx::query_scalar(
            "select id from resources
             where project_id = $1 and parent_id is null and deleting_at is null
             order by id for update skip locked",
        )
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await?;
        for id in leftovers {
            crate::reconcile::request_delete(&mut tx, id, None).await?;
        }
        tx.commit().await?;
        return Ok(Finalized::Waiting);
    }
    // Completed imports hold a template, a source volume and a VMID that the
    // row cascade would orphan: the image worker reclaims them first.
    if images::pending(&mut tx, &crate::queue::Queue::new(pool), project_id).await? {
        tx.commit().await?;
        return Ok(Finalized::Waiting);
    }
    // The backup rows are the only record of archives on Proxmox backup
    // storage: the backup provider deletes each archive and then its row.
    if backups::pending(&mut tx, &crate::queue::Queue::new(pool), project_id).await? {
        tx.commit().await?;
        return Ok(Finalized::Waiting);
    }
    let connection_secrets = secrets::of_connections(&mut tx, project_id).await?;
    cascade_in(&mut tx, project_id).await?;
    // The Tailscale connection goes with the project row; its secret, which has
    // no Proxmox asset, goes right after it in the same transaction.
    if !delete_project_row(&mut tx, project_id).await?
        || !secrets::delete(&mut tx, &connection_secrets).await?
    {
        // Something still references the project or a secret: undo the cascade
        // too and keep the project (fail closed).
        tx.rollback().await?;
        return Ok(Finalized::Waiting);
    }
    tx.commit().await?;
    Ok(Finalized::Done)
}

/// Deletes the deleting project's row, so its name can be used again and its
/// memberships, grants and image rows go with it (their foreign keys cascade).
/// Operations and audit records keep the project id as plain data and stay.
/// Says `false` when a foreign key still points at the project (a blocking
/// rule such as `resources`): the project stays and the WARN log names the
/// table and constraint. The caller must roll back, as the error aborted the
/// transaction.
async fn delete_project_row(conn: &mut PgConnection, project_id: Uuid) -> Result<bool> {
    match sqlx::query("delete from projects where id = $1 and deleting_at is not null")
        .bind(project_id)
        .execute(conn)
        .await
    {
        Ok(_) => Ok(true),
        // `restrict` (23001) and `no action` (23503) foreign keys report differently.
        Err(sqlx::Error::Database(error))
            if matches!(error.code().as_deref(), Some("23001" | "23503")) =>
        {
            tracing::warn!(
                %project_id,
                table = error.table().unwrap_or("unknown"),
                constraint = error.constraint().unwrap_or("unknown"),
                "project delete is blocked: a foreign key still references the project"
            );
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

// Keep the destination network available while an adoption can still finish.
async fn adoption_pending(conn: &mut PgConnection, project_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from adoptions where project_id = $1 and vm_id is not null
                        and status <> 'confirmed')",
    )
    .bind(project_id)
    .fetch_one(conn)
    .await?)
}

#[cfg(test)]
mod backup_tests;
#[cfg(test)]
mod tests;
