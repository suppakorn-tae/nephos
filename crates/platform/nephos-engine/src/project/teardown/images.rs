//! Image builds of a deleting project: queues their cleanup and says whether any is still active or holds Proxmox assets.

use nephos_prov_image::import::JOB_TYPE;
use sqlx::PgConnection;
use uuid::Uuid;

use super::Result;
use crate::queue::{NewJob, Queue};

/// Whether the project's image builds still block the row cascade. Queues the
/// existing image job (`image_import:<build>`, the one the API enqueued at
/// admission) of every build that is pending or still names a template, source
/// volume or reserved VMID, so the image worker reclaims them through its
/// guarded cleanup. A job that already exists is left as it is (ARC-03); the
/// finalize job asks again until the builds are clean.
///
/// A pending build, a test clone reservation and an unfinished shared catalog
/// copy of one of the project's builds all count as active or unknown: they
/// keep the project waiting. Shared catalog images are never touched.
pub(super) async fn pending(
    conn: &mut PgConnection,
    queue: &Queue,
    project_id: Uuid,
) -> Result<bool> {
    let builds: Vec<Uuid> = sqlx::query_scalar(
        "select b.id from image_builds b join image_releases r on r.id = b.release_id
         where r.project_id = $1
           and (b.test_result = 'pending' or b.template_vmid is not null
                or b.nas_volid is not null or b.import_test_vmid is not null)
         order by b.id",
    )
    .bind(project_id)
    .fetch_all(&mut *conn)
    .await?;
    for build in &builds {
        queue
            .enqueue_in(
                &mut *conn,
                &NewJob::new(JOB_TYPE, format!("{JOB_TYPE}:{build}")),
            )
            .await?;
    }
    if !builds.is_empty() {
        return Ok(true);
    }
    Ok(sqlx::query_scalar(
        "select exists (select 1 from image_builds
                        where test_result = 'pending' and catalog_copy->>'project' = $1::text)",
    )
    .bind(project_id)
    .fetch_one(conn)
    .await?)
}
