//! Provider lifecycle tests against a mock Proxmox server and isolated database.
use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
    response::IntoResponse,
};
use nephos_core::{
    ids::{ProjectId, ResourceId},
    kinds::Kind,
};
use nephos_store::{Database, TestDatabase};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(crate) struct Mock {
    pub(crate) guest: Option<crate::attachment::tests::Guest>,
    pub(crate) disk: bool,
    pub(crate) size_gib: u64,
    pub(crate) resizes: usize,
    pub(crate) lose_resize_reply: bool,
    pub(crate) resize_running: bool,
    active: bool,
    task_error: bool,
    lose_create: bool,
    lose_delete: bool,
    posts: usize,
    pub(crate) deletes: usize,
    pub(crate) vmid: u32,
}
async fn handler(
    State(state): State<Arc<Mutex<Mock>>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> impl IntoResponse {
    let mut m = state.lock().unwrap();
    let p = uri.path();
    let (code, value) = if p.ends_with("/qemu/10010/resize") && method == Method::PUT {
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "disk=scsi2&size=12G&digest=abcd"
        );
        m.resizes += 1;
        m.size_gib = 12;
        if std::mem::take(&mut m.lose_resize_reply) {
            (500, json!({}))
        } else {
            (
                200,
                json!("UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:resize:10010:nephos@pve!panel:"),
            )
        }
    } else if p.contains(":resize:") && p.ends_with("/status") {
        if m.resize_running {
            (200, json!({"status":"running"}))
        } else {
            (200, json!({"status":"stopped","exitstatus":"OK"}))
        }
    } else if let Some(response) = m
        .guest
        .as_mut()
        .and_then(|guest| guest.respond(p, &method, &body))
    {
        response
    } else if p.ends_with("/cluster/resources") {
        (200, json!([]))
    } else if p.ends_with("/cluster/status") {
        (200, json!([{ "type": "cluster", "quorate": 1 }]))
    } else if p.ends_with("/cluster/nextid") {
        (200, json!(m.vmid))
    } else if p.ends_with("/access/permissions") {
        (200, json!({"/vms":{"VM.Audit":1}}))
    } else if p.ends_with("/status") {
        (200, json!({"type":"lvmthin","shared":0}))
    } else if p.ends_with("/tasks") {
        if m.task_error {
            (500, json!({}))
        } else {
            (
                200,
                if m.active || m.resize_running {
                    json!([{"upid":"active"}])
                } else {
                    json!([])
                },
            )
        }
    } else if p.ends_with("/content") && method == Method::GET {
        (
            200,
            if m.disk {
                json!([{"volid":format!("local-lvm:vm-{}-disk-0",m.vmid),"vmid":m.vmid,"content":"images","size":m.size_gib << 30}])
            } else {
                json!([])
            },
        )
    } else if p.ends_with("/content") && method == Method::POST {
        m.size_gib = std::str::from_utf8(&body)
            .unwrap()
            .split('&')
            .find_map(|field| field.strip_prefix("size=")?.strip_suffix('G'))
            .unwrap()
            .parse()
            .unwrap();
        m.posts += 1;
        m.disk = true;
        if m.lose_create {
            m.lose_create = false;
            (500, json!({}))
        } else {
            (200, json!(format!("local-lvm:vm-{}-disk-0", m.vmid)))
        }
    } else if method == Method::DELETE {
        m.deletes += 1;
        m.disk = false;
        if m.lose_delete {
            m.lose_delete = false;
            (500, json!({}))
        } else {
            (
                200,
                json!("UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:imgdel:10000:nephos@pve!panel:"),
            )
        }
    } else {
        (501, json!({"path":p}))
    };
    (
        StatusCode::from_u16(code).unwrap(),
        axum::Json(json!({"data":value})),
    )
}

pub(crate) async fn setup() -> (TestDatabase, VolumeCtx, Volume, Arc<Mutex<Mock>>) {
    let test = TestDatabase::new().await.unwrap();
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let project: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let class: Uuid =
        sqlx::query_scalar("insert into storage_classes (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let host: Uuid = sqlx::query_scalar("insert into hosts (name,pve_node,cpu_threads,memory_mib) values ('node-1','node-1',4,8192) returning id").fetch_one(pool).await.unwrap();
    sqlx::query("insert into host_storages (host_id,pve_storage,storage_class_id,total_bytes,used_bytes,observed_at) values ($1,'local-lvm',$2,107374182400,0,now())").bind(host).bind(class).execute(pool).await.unwrap();
    let id: Uuid = sqlx::query_scalar(
        "insert into resources (project_id,kind,name) values ($1,'volume','disk') returning id",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into volumes (id,size_gib,storage_class_id,serial) values ($1,10,$2,'test')",
    )
    .bind(id)
    .bind(class)
    .execute(pool)
    .await
    .unwrap();
    let state = Arc::new(Mutex::new(Mock {
        vmid: 10000,
        size_gib: 10,
        ..Default::default()
    }));
    let app = Router::new().fallback(handler).with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = pve_client::Config::new(
        &format!("http://{addr}"),
        "nephos@pve!panel",
        "00000000-1111-2222-3333-444444444444",
    )
    .unwrap();
    let ctx = VolumeCtx {
        pool: pool.clone(),
        pve: PveClient::new(config).unwrap(),
    };
    let resource = Resource::new(
        ResourceId::from(id),
        ProjectId::from(project),
        Kind::Volume,
        "disk",
        None,
        VolumeSpec {
            size_gib: 10,
            storage_class_id: Some(class),
            vm_id: None,
        },
        VolumeStatus::default(),
        None,
        OffsetDateTime::now_utc(),
    )
    .unwrap();
    (test, ctx, resource, state)
}

async fn reservations(ctx: &VolumeCtx) -> i64 {
    sqlx::query_scalar("select count(*) from vmids where purpose = 'volume'")
        .fetch_one(&ctx.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn lost_create_response_is_retried_without_duplicate_disk() {
    let (_db, ctx, mut r, mock) = setup().await;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    let vmid = r.status.placement.as_ref().unwrap().owner_vmid as u32;
    mock.lock().unwrap().vmid = vmid;
    mock.lock().unwrap().lose_create = true;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Done
    ));
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Done
    ));
    assert_eq!(mock.lock().unwrap().posts, 1);
    assert_eq!(reservations(&ctx).await, 1);
}

#[tokio::test]
async fn lost_delete_response_never_releases_until_absent_and_no_active_task() {
    let (_db, ctx, mut r, mock) = setup().await;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    mock.lock().unwrap().vmid = r.status.placement.as_ref().unwrap().owner_vmid as u32;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    {
        let mut m = mock.lock().unwrap();
        m.active = true;
    }
    assert!(matches!(
        VolumeProvider.delete(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(reservations(&ctx).await, 1);
    {
        let mut m = mock.lock().unwrap();
        m.active = false;
        m.lose_delete = true;
    }
    assert!(matches!(
        VolumeProvider.delete(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    {
        let mut m = mock.lock().unwrap();
        m.active = true;
    }
    assert!(matches!(
        VolumeProvider.delete(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(reservations(&ctx).await, 1);
    {
        let mut m = mock.lock().unwrap();
        m.active = false;
        m.task_error = true;
    }
    assert!(matches!(
        VolumeProvider.delete(&ctx, &mut r).await,
        Outcome::Wait(..)
    ));
    assert_eq!(reservations(&ctx).await, 1);
    mock.lock().unwrap().task_error = false;
    assert!(matches!(
        VolumeProvider.delete(&ctx, &mut r).await,
        Outcome::Done
    ));
    assert_eq!(reservations(&ctx).await, 0);
    assert!(matches!(
        VolumeProvider.delete(&ctx, &mut r).await,
        Outcome::Done
    ));
    assert_eq!(mock.lock().unwrap().deletes, 1);
}

#[tokio::test]
async fn detached_volume_can_grow_before_allocation_with_room_for_the_new_size() {
    let (_db, ctx, mut r, mock) = setup().await;
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    sqlx::query("update volumes set size_gib = 12")
        .execute(&ctx.pool)
        .await
        .unwrap();
    sqlx::query("update host_storages set disk_limit_gib = 10")
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Failed(_)
    ));
    assert_eq!(mock.lock().unwrap().posts, 0);
    sqlx::query("update host_storages set disk_limit_gib = 12")
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Progress(_)
    ));
    assert!(matches!(
        VolumeProvider.reconcile(&ctx, &mut r).await,
        Outcome::Done
    ));
    assert_eq!(r.status.observed_size_bytes, Some(12 << 30));
    assert_eq!(mock.lock().unwrap().posts, 1);
}
