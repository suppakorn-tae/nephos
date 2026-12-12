//! Tests for the device access store (devices.rs): registering a
//! Proxmox-mapped device, granting it to one project, revoking the grant,
//! and refusing a second holder. Each test gets a fresh database and
//! returns early when no test PostgreSQL is reachable.

use super::*;
use crate::{Database, TestDatabase};
use uuid::Uuid;

async fn db() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-store: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
            return None;
        }
    };
    let db = Database::connect(test.url()).await.expect("connect");
    Some((test, db))
}

/// A host row; devices hang off it.
async fn host(pool: &sqlx::PgPool, node: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into hosts (name, pve_node, cpu_threads, memory_mib) \
         values ($1, $1, 16, 32768) returning id",
    )
    .bind(node)
    .fetch_one(pool)
    .await
    .expect("host")
}

/// A project row; the name check wants a DNS-like label.
async fn project(pool: &sqlx::PgPool, name: &str) -> Uuid {
    sqlx::query_scalar("insert into projects (name) values ($1) returning id")
        .bind(name)
        .fetch_one(pool)
        .await
        .expect("project")
}

/// A device row for a granted/revoke fixture: straight insert, independent
/// of [`register`].
async fn device(pool: &sqlx::PgPool, host_id: Uuid, mapping: &str) -> Uuid {
    sqlx::query_scalar(
        "insert into devices (host_id, pve_mapping, kind, name) \
         values ($1, $2, 'gpu', $2) returning id",
    )
    .bind(host_id)
    .bind(mapping)
    .fetch_one(pool)
    .await
    .expect("device")
}

/// Every `project_device_access` row, as (device, project) pairs.
async fn access_rows(pool: &sqlx::PgPool) -> Vec<(Uuid, Uuid)> {
    sqlx::query_as(
        "select device_id, project_id from project_device_access order by device_id, project_id",
    )
    .fetch_all(pool)
    .await
    .expect("access rows")
}

fn new_device(host_id: Uuid, mapping: &str) -> NewDevice {
    NewDevice {
        host_id,
        pve_mapping: mapping.to_owned(),
        kind: DeviceKind::Pci,
        name: format!("gpu {mapping}"),
    }
}

#[tokio::test]
async fn register_stores_the_device_and_is_idempotent() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;

    let first = register(pool, &new_device(host_id, "pci_0000:06:00.0"))
        .await
        .expect("register");
    assert_eq!(first.pve_mapping, "pci_0000:06:00.0");
    assert_eq!(first.kind, DeviceKind::Pci);
    assert_eq!(first.vm_id, None);
    assert_eq!(
        get(pool, first.id).await.expect("get").expect("row").id,
        first.id
    );

    // The same call twice is the same result (ARC-03): the stored row comes
    // back, no second row.
    let again = register(pool, &new_device(host_id, "pci_0000:06:00.0"))
        .await
        .expect("re-register");
    assert_eq!(again.id, first.id);
    let count: (i64,) = sqlx::query_as("select count(*) from devices")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(count.0, 1);
}

#[tokio::test]
async fn register_refuses_a_changed_mapping_and_an_unknown_host() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let stored = register(pool, &new_device(host_id, "usb0"))
        .await
        .expect("register");

    // The same mapping with different values is refused and never
    // overwrites the stored device.
    let changed = NewDevice {
        host_id,
        pve_mapping: "usb0".to_owned(),
        kind: DeviceKind::Usb,
        name: "something else".to_owned(),
    };
    let error = register(pool, &changed).await.expect_err("changed mapping");
    assert!(matches!(error, DeviceError::MappingRegistered));
    assert_eq!(
        get(pool, stored.id).await.expect("get").expect("row").name,
        stored.name
    );

    // A host that does not exist is refused; nothing is written.
    let unknown = NewDevice {
        host_id: Uuid::now_v7(),
        ..new_device(host_id, "pci_0000:05:00.0")
    };
    let error = register(pool, &unknown).await.expect_err("unknown host");
    assert!(matches!(error, DeviceError::HostNotFound));
    let count: (i64,) = sqlx::query_as("select count(*) from devices")
        .fetch_one(pool)
        .await
        .expect("count");
    assert_eq!(count.0, 1);
}

#[tokio::test]
async fn grant_gives_one_project_the_device() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let device_id = device(pool, host_id, "pci_0000:06:00.0").await;
    let project_a = project(pool, "alpha").await;

    let outcome = grant(pool, device_id, project_a).await.expect("grant");
    assert_eq!(outcome, GrantOutcome::Granted);
    assert_eq!(access_rows(pool).await, vec![(device_id, project_a)]);

    // The view shows the holder.
    let view = view(pool, device_id).await.expect("view").expect("row");
    assert_eq!(view.holder_project_id, Some(project_a));
    assert_eq!(view.holder_project_name.as_deref(), Some("alpha"));
    assert_eq!(view.vm_id, None);
    assert_eq!(view.vm_name, None);
}

#[tokio::test]
async fn grant_refuses_a_second_holder_and_writes_nothing() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let device_id = device(pool, host_id, "pci_0000:06:00.0").await;
    let project_a = project(pool, "alpha").await;
    let project_b = project(pool, "beta").await;

    grant(pool, device_id, project_a).await.expect("grant");
    // DEV-02: one holder at a time. The second grant is refused...
    let error = grant(pool, device_id, project_b)
        .await
        .expect_err("second holder");
    assert!(matches!(error, DeviceError::SecondHolder));
    // ...and leaves the tables exactly as they were: project B holds
    // nothing, project A still holds the device.
    assert_eq!(access_rows(pool).await, vec![(device_id, project_a)]);

    // Revoking frees the device: project B can now take it.
    assert!(revoke(pool, device_id, project_a).await.expect("revoke"));
    assert_eq!(
        grant(pool, device_id, project_b)
            .await
            .expect("grant after revoke"),
        GrantOutcome::Granted
    );
    assert_eq!(access_rows(pool).await, vec![(device_id, project_b)]);
}

#[tokio::test]
async fn grant_to_the_same_project_twice_is_a_no_op() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let device_id = device(pool, host_id, "usb0").await;
    let project_a = project(pool, "alpha").await;

    assert_eq!(
        grant(pool, device_id, project_a).await.expect("grant"),
        GrantOutcome::Granted
    );
    // Idempotent: the project already holds it; still one row.
    assert_eq!(
        grant(pool, device_id, project_a)
            .await
            .expect("grant again"),
        GrantOutcome::AlreadyHeld
    );
    assert_eq!(access_rows(pool).await, vec![(device_id, project_a)]);
}

#[tokio::test]
async fn grant_refuses_unknown_ids_and_a_deleting_project() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let device_id = device(pool, host_id, "usb0").await;
    let project_a = project(pool, "alpha").await;
    let deleting = project(pool, "gamma").await;
    sqlx::query("update projects set deleting_at = now() where id = $1")
        .bind(deleting)
        .execute(pool)
        .await
        .expect("mark deleting");

    assert!(matches!(
        grant(pool, Uuid::now_v7(), project_a)
            .await
            .expect_err("unknown device"),
        DeviceError::DeviceNotFound
    ));
    assert!(matches!(
        grant(pool, device_id, Uuid::now_v7())
            .await
            .expect_err("unknown project"),
        DeviceError::ProjectNotFound
    ));
    assert!(matches!(
        grant(pool, device_id, deleting)
            .await
            .expect_err("deleting project"),
        DeviceError::ProjectDeleting
    ));
    // Every refusal left no row behind.
    assert!(access_rows(pool).await.is_empty());
}

#[tokio::test]
async fn revoke_removes_the_grant_and_is_idempotent() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let device_id = device(pool, host_id, "usb0").await;
    let project_a = project(pool, "alpha").await;

    grant(pool, device_id, project_a).await.expect("grant");
    assert!(revoke(pool, device_id, project_a).await.expect("revoke"));
    assert!(access_rows(pool).await.is_empty());
    // Revoking again, and revoking a grant that was never there, change
    // nothing and answer the same way.
    assert!(
        !revoke(pool, device_id, project_a)
            .await
            .expect("revoke again")
    );
    assert!(
        !revoke(pool, Uuid::now_v7(), project_a)
            .await
            .expect("unknown device")
    );
    assert!(access_rows(pool).await.is_empty());
}

#[tokio::test]
async fn listings_show_only_granted_devices() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    let host_id = host(pool, "node-1").await;
    let held = device(pool, host_id, "usb0").await;
    let free = device(pool, host_id, "pci_0000:05:00.0").await;
    let project_a = project(pool, "alpha").await;
    let project_b = project(pool, "beta").await;

    grant(pool, held, project_a).await.expect("grant");

    // The admin listing shows every device, held and free.
    let all = list(pool).await.expect("list");
    assert_eq!(all.len(), 2);
    let held_view = all.iter().find(|d| d.id == held).expect("held");
    assert_eq!(held_view.holder_project_id, Some(project_a));
    let free_view = all.iter().find(|d| d.id == free).expect("free");
    assert_eq!(free_view.holder_project_id, None);
    assert_eq!(free_view.holder_project_name, None);

    // The project listing shows only the devices it may use (DEV-03).
    let mine = for_project(pool, project_a).await.expect("for_project");
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].id, held);
    assert_eq!(mine[0].holder_project_id, Some(project_a));
    let theirs = for_project(pool, project_b).await.expect("for_project");
    assert!(theirs.is_empty());
}

#[tokio::test]
async fn view_of_an_unknown_device_is_none() {
    let Some((_t, db)) = db().await else { return };
    let pool = db.pool();
    assert!(view(pool, Uuid::now_v7()).await.expect("view").is_none());
    assert!(get(pool, Uuid::now_v7()).await.expect("get").is_none());
}
