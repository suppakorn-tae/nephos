//! Tests of the settled-build reclaim: a scripted Proxmox and a real database.

use std::time::Duration;

use sqlx::PgPool;
use uuid::Uuid;

use super::reclaim_project_build;
use crate::download::tests::Fake;
use crate::testutil::{fresh_db, hold_template_vmid};

const VOLID: &str = "backup-nfs:import/nephos-build.qcow2";

/// A project with one release and one build; returns (project, build).
async fn project_build(pool: &PgPool, result: &str, deleting: bool, shared: bool) -> (Uuid, Uuid) {
    hold_template_vmid(pool, 9001).await;
    sqlx::query_as(
        "with p as (insert into projects (name, deleting_at)
                    values ('img-' || substr(uuidv7()::text, 25), case when $1 then now() end) returning id),
         r as (insert into image_releases (project_id, distro, release, display_name)
               select case when $2 then null else id end, 'custom', 'custom-image', 'Custom'
               from p returning id)
         insert into image_builds (release_id, serial, reason, test_result, template_vmid,
                                   nas_volid, import_url, import_download_node,
                                   import_download_storage)
         select r.id, '1', 'manual', $3::test_result, 9001, $4,
                'https://example.com/image.qcow2', 'node-1', 'backup-nfs' from r
         returning (select id from p), id",
    )
    .bind(deleting)
    .bind(shared)
    .bind(result)
    .bind(VOLID)
    .fetch_one(pool)
    .await
    .expect("project build")
}

fn proxmox() -> Fake {
    let fake = Fake::default();
    fake.state(|s| {
        s.vms.insert(9001, true);
        s.volumes.insert(VOLID.to_owned());
    });
    fake
}

async fn holds(pool: &PgPool, build: Uuid) -> (Option<i32>, Option<String>, bool) {
    sqlx::query_as(
        "select template_vmid, nas_volid, exists (select 1 from vmids where vmid = 9001)
         from image_builds where id = $1",
    )
    .bind(build)
    .fetch_one(pool)
    .await
    .expect("read build")
}

#[tokio::test]
async fn a_completed_import_loses_template_volume_and_reservation_once() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, build) = project_build(pool, "full", true, false).await;
    let fake = proxmox();
    let timeout = Duration::from_secs(1);

    assert!(
        reclaim_project_build(pool, &fake, build, timeout)
            .await
            .expect("reclaim")
    );
    fake.state(|s| assert!(s.vms.is_empty() && s.volumes.is_empty()));
    assert_eq!(holds(pool, build).await, (None, None, false));

    // Running it again has nothing left to do (ARC-03).
    assert!(
        !reclaim_project_build(pool, &fake, build, timeout)
            .await
            .expect("repeat")
    );
}

#[tokio::test]
async fn a_failed_volume_delete_keeps_the_references_and_retries() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let (_, build) = project_build(pool, "failed", true, false).await;
    let fake = proxmox();
    let timeout = Duration::from_secs(1);

    fake.state(|s| s.fail_delete_volume = true);
    reclaim_project_build(pool, &fake, build, timeout)
        .await
        .expect_err("the volume delete fails");
    fake.state(|s| assert!(s.vms.is_empty() && s.volumes.len() == 1));
    assert_eq!(
        holds(pool, build).await,
        (Some(9001), Some(VOLID.to_owned()), true),
        "the build still names what is left"
    );

    fake.state(|s| s.fail_delete_volume = false);
    assert!(
        reclaim_project_build(pool, &fake, build, timeout)
            .await
            .expect("retry")
    );
    fake.state(|s| assert!(s.vms.is_empty() && s.volumes.is_empty()));
    assert_eq!(holds(pool, build).await, (None, None, false));
}

#[tokio::test]
async fn other_builds_are_left_alone() {
    let Some((_t, db)) = fresh_db().await else {
        return;
    };
    let pool = db.pool();
    let timeout = Duration::from_secs(1);
    for (result, deleting, shared) in [
        ("full", false, false),
        ("full", true, true),
        ("pending", true, false),
    ] {
        let (_, build) = project_build(pool, result, deleting, shared).await;
        let fake = proxmox();
        assert!(
            !reclaim_project_build(pool, &fake, build, timeout)
                .await
                .expect("not reclaimed")
        );
        fake.state(|s| assert!(s.vms.len() == 1 && s.volumes.len() == 1));
        sqlx::query("delete from image_builds where id = $1")
            .bind(build)
            .execute(pool)
            .await
            .expect("clear");
    }

    let (_, build) = project_build(pool, "full", true, false).await;
    sqlx::query("insert into vmids (vmid, purpose) values (9002, 'vm') on conflict do nothing;")
        .execute(pool)
        .await
        .expect("test clone vmid");
    sqlx::query(
        "update image_builds set import_test_started_at = now(), import_test_vmid = 9002
         where id = $1",
    )
    .bind(build)
    .execute(pool)
    .await
    .expect("reserve a test clone");
    let fake = proxmox();
    assert!(
        !reclaim_project_build(pool, &fake, build, timeout)
            .await
            .expect("operator state")
    );
    fake.state(|s| assert!(s.vms.len() == 1 && s.volumes.len() == 1));
}
