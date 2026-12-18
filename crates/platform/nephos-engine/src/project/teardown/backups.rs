//! Backup archives of a deleting project: queues their reclaim and says whether any backup row remains.

use sqlx::PgConnection;
use uuid::Uuid;

use super::Result;
use crate::backup_reclaim::JOB_TYPE;
use crate::queue::{NewJob, Queue};

/// Whether the project still has backup rows, which are the only record of
/// archives on Proxmox backup storage (the rows of deleted VMs are kept on
/// purpose). Queues the reclaim job (`backup_reclaim:<backup>`) of every row, so
/// the backup provider deletes the archive through its guarded call and then
/// the row. A job that already exists is left as it is (ARC-03); the finalize
/// job asks again until no row is left, so a failed archive delete keeps the
/// project waiting and the row cascade never forgets an archive.
pub(super) async fn pending(
    conn: &mut PgConnection,
    queue: &Queue,
    project_id: Uuid,
) -> Result<bool> {
    let backups: Vec<Uuid> =
        sqlx::query_scalar("select id from backups where project_id = $1 order by id")
            .bind(project_id)
            .fetch_all(&mut *conn)
            .await?;
    for backup in &backups {
        queue
            .enqueue_in(
                &mut *conn,
                &NewJob::new(JOB_TYPE, format!("{JOB_TYPE}:{backup}")),
            )
            .await?;
    }
    Ok(!backups.is_empty())
}
