//! Tests of the finalize job with project image builds: a completed import is reclaimed before the cascade.

use std::{collections::BTreeSet, sync::Mutex, time::Duration};

use nephos_prov_image::download::{ImageOps, ImportVm, OpsResult};
use nephos_prov_image::import::reclaim::reclaim_project_build;
use pve_client::{
    CloneRequest, DownloadUrlRequest, Error as PveError, ProjectImage, ProjectImageTransfer, Upid,
};

use super::*;

/// A Proxmox that only knows the template VMs and volumes of the cleanup.
#[derive(Default)]
struct Pve {
    vms: Mutex<BTreeSet<u32>>,
    volumes: Mutex<BTreeSet<String>>,
    fail_volume: Mutex<bool>,
}

fn unused<T>() -> OpsResult<T> {
    Err(PveError::Config("not part of the cleanup".into()))
}

#[async_trait::async_trait]
impl ImageOps for Pve {
    async fn online_nodes(&self) -> OpsResult<Vec<String>> {
        unused()
    }
    async fn download_url(&self, _: &DownloadUrlRequest) -> OpsResult<Option<Upid>> {
        unused()
    }
    async fn project_image_transfer(
        &self,
        _: &ProjectImage,
        _: &std::path::Path,
    ) -> OpsResult<ProjectImageTransfer> {
        unused()
    }
    async fn upload_project_image(
        &self,
        _: &ProjectImage,
        _: tokio::fs::File,
        _: Duration,
    ) -> OpsResult<Upid> {
        unused()
    }
    async fn delete_volume(&self, _: &str, _: &str, volid: &str) -> OpsResult<Option<Upid>> {
        if *self.fail_volume.lock().expect("flag") {
            return Err(PveError::Config("storage unreachable".into()));
        }
        self.volumes.lock().expect("volumes").remove(volid);
        Ok(None)
    }
    async fn create_vm_from_import(&self, _: &ImportVm) -> OpsResult<Option<Upid>> {
        unused()
    }
    async fn nephos_vm_exists(&self, _: u32) -> OpsResult<bool> {
        unused()
    }
    async fn finish_create(&self, _: u32, _: Uuid) -> OpsResult<()> {
        unused()
    }
    async fn make_template(&self, _: u32) -> OpsResult<Option<Upid>> {
        unused()
    }
    async fn clone_vm(&self, _: &CloneRequest) -> OpsResult<Option<Upid>> {
        unused()
    }
    async fn delete_vm(&self, vmid: u32) -> OpsResult<Option<Upid>> {
        self.vms.lock().expect("vms").remove(&vmid);
        Ok(None)
    }
    async fn wait_task(&self, _: &Upid, _: Duration) -> OpsResult<()> {
        unused()
    }
}

/// One image build under a release with its template, volume and VMID reservation.
async fn build(pool: &PgPool, project: Option<Uuid>, vmid: i32, result: &str) -> Uuid {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'template')")
        .bind(vmid)
        .execute(pool)
        .await
        .expect("reserve template vmid");
    sqlx::query_scalar(
        "with r as (insert into image_releases (project_id, distro, release, display_name)
                    values ($1, 'custom', 'image-' || $2::text, 'Image') returning id)
         insert into image_builds (release_id, serial, reason, test_result, template_vmid,
                                   nas_volid, import_url, import_download_node,
                                   import_download_storage)
         select id, '1', 'manual', $3::test_result, $2, 'nas:import/' || $2::text || '.qcow2',
                'https://example.com/i.qcow2', 'node-1', 'nas' from r
         returning id",
    )
    .bind(project)
    .bind(vmid)
    .bind(result)
    .fetch_one(pool)
    .await
    .expect("insert build")
}

async fn deleting_project(pool: &PgPool, name: &str) -> Uuid {
    let project = insert_project(pool, name).await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("mark project deleting");
    project
}

async fn job_keys(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("select dedupe_key from jobs where job_type = 'image_import' order by 1")
        .fetch_all(pool)
        .await
        .expect("read jobs")
}

async fn vmid_held(pool: &PgPool, vmid: i32) -> bool {
    sqlx::query_scalar("select exists (select 1 from vmids where vmid = $1)")
        .bind(vmid)
        .fetch_one(pool)
        .await
        .expect("read vmids")
}

async fn exists(pool: &PgPool, sql: &'static str, id: Uuid) -> bool {
    sqlx::query_scalar(sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("exists")
}

#[tokio::test]
async fn a_completed_import_is_reclaimed_before_the_project_goes() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = deleting_project(pool, "teardown-images").await;
    let import = build(pool, Some(project), 9001, "full").await;
    let shared = build(pool, None, 9002, "full").await;
    let pve = Pve::default();
    pve.vms.lock().expect("vms").extend([9001, 9002]);
    pve.volumes.lock().expect("volumes").extend([
        "nas:import/9001.qcow2".to_owned(),
        "nas:import/9002.qcow2".to_owned(),
    ]);

    // No resources row exists, yet the first pass waits and queues the cleanup.
    assert_eq!(
        finalize(pool, project).await.expect("first"),
        Finalized::Waiting
    );
    assert_eq!(job_keys(pool).await, vec![format!("image_import:{import}")]);

    // An interrupted cleanup leaves the references, so the project keeps waiting.
    *pve.fail_volume.lock().expect("flag") = true;
    let timeout = Duration::from_secs(1);
    reclaim_project_build(pool, &pve, import, timeout)
        .await
        .expect_err("the volume delete fails");
    assert_eq!(
        finalize(pool, project).await.expect("failed"),
        Finalized::Waiting
    );
    assert_eq!(
        job_keys(pool).await.len(),
        1,
        "the queued job is not duplicated"
    );

    // The retry succeeds and the next finalize pass cascades.
    *pve.fail_volume.lock().expect("flag") = false;
    assert!(
        reclaim_project_build(pool, &pve, import, timeout)
            .await
            .expect("retry")
    );
    assert_eq!(
        finalize(pool, project).await.expect("done"),
        Finalized::Done
    );
    assert_eq!(
        finalize(pool, project).await.expect("again"),
        Finalized::Done
    );

    // Deleting the project row now cascades only rows that name nothing in Proxmox.
    sqlx::query("delete from projects where id = $1")
        .bind(project)
        .execute(pool)
        .await
        .expect("delete the project");
    assert!(
        !exists(
            pool,
            "select exists (select 1 from image_builds where id = $1)",
            import
        )
        .await
    );
    assert!(!vmid_held(pool, 9001).await, "the reservation is released");
    // Only the shared catalog image is left, with its template, volume and VMID.
    assert_eq!(*pve.vms.lock().expect("vms"), BTreeSet::from([9002]));
    assert_eq!(pve.volumes.lock().expect("volumes").len(), 1);
    assert!(
        exists(
            pool,
            "select exists (select 1 from image_builds where id = $1 and template_vmid = 9002)",
            shared
        )
        .await
    );
    assert!(vmid_held(pool, 9002).await);
}

#[tokio::test]
async fn an_active_or_unknown_import_keeps_the_project_waiting() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let project = deleting_project(pool, "teardown-active-images").await;
    let import = build(pool, Some(project), 9001, "pending").await;
    assert_eq!(
        finalize(pool, project).await.expect("pending"),
        Finalized::Waiting
    );

    // Failed, but a test clone still holds a VMID that only an operator settles.
    sqlx::query("insert into vmids (vmid, purpose) values (9003, 'vm')")
        .execute(pool)
        .await
        .expect("reserve a test clone vmid");
    sqlx::query(
        "update image_builds set test_result = 'failed', import_test_started_at = now(),
                import_test_vmid = 9003 where id = $1",
    )
    .bind(import)
    .execute(pool)
    .await
    .expect("hold a test clone");
    assert_eq!(
        finalize(pool, project).await.expect("clone"),
        Finalized::Waiting
    );

    // Settled and clean, but a shared copy of the project's image is still running.
    sqlx::query(
        "update image_builds set template_vmid = null, nas_volid = null,
                import_test_vmid = null where id = $1",
    )
    .bind(import)
    .execute(pool)
    .await
    .expect("clean the build");
    let copy = build(pool, None, 9004, "pending").await;
    sqlx::query("update image_builds set catalog_copy = jsonb_build_object('project', $2::uuid::text) where id = $1")
        .bind(copy)
        .bind(project)
        .execute(pool)
        .await
        .expect("mark the copy");
    assert_eq!(
        finalize(pool, project).await.expect("copy"),
        Finalized::Waiting
    );

    sqlx::query("update image_builds set test_result = 'full' where id = $1")
        .bind(copy)
        .execute(pool)
        .await
        .expect("settle the copy");
    assert_eq!(
        finalize(pool, project).await.expect("clean"),
        Finalized::Done
    );
}
