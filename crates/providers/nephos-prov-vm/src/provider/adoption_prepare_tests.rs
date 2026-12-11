//! Exercise adoption preparation against migrated Postgres and mock Proxmox.

#[path = "../../../../clients/pve-client/tests/common/mod.rs"]
mod fake_pve;

use fake_pve::Fake;
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;

pub(super) const TASK: &str =
    "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmclone:9001:nephos@pve!panel:";
pub(super) const SOURCE: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
pub(super) const COPY: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
pub(super) const GENID: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
pub(super) const DIGEST: &str = "0123456789abcdef0123456789abcdef01234567";
pub(super) const COPY_CONFIG: &str = "/nodes/node-1/qemu/10001/config";
const SOURCE_CLONE: &str = "/nodes/node-1/qemu/9001/clone";

pub(super) async fn fixture() -> Option<(TestDatabase, Database, Uuid, Uuid)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) => {
            eprintln!("no test Postgres: {error}");
            return None;
        }
    };
    let db = Database::connect(test.url()).await.unwrap();
    let pool = db.pool();
    let project: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let vpc = Uuid::now_v7();
    let subnet = Uuid::now_v7();
    let vm = Uuid::now_v7();
    let adoption = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name, phase) values
                 ($1, $4, 'vpc', 'vpc-1', 'ready'), ($2, $4, 'subnet', 'subnet-1', 'ready'),
                 ($3, $4, 'vm', 'new-guest', 'pending')",
    )
    .bind(vpc)
    .bind(subnet)
    .bind(vm)
    .bind(project)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 1, 'zone1')")
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into subnets (id, vpc_id, cidr, vni, vnet_id)
                 values ($1, $2, '10.10.40.0/24', 101, 'vnet1')",
    )
    .bind(subnet)
    .bind(vpc)
    .execute(pool)
    .await
    .unwrap();
    let storage: Uuid =
        sqlx::query_scalar("insert into storage_classes (name) values ('fast') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines (id, vmid, subnet_id, boot_storage_class_id,
                    vcpu, memory_mib, boot_disk_gib, mac_address, login_user, desired_power)
                 values ($1, 10001, $2, $3, 2, 4096, 20, '02:00:00:00:00:0a', 'ubuntu', 'stopped')",
    )
    .bind(vm)
    .bind(subnet)
    .bind(storage)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("insert into adoptions (id, project_id, source_vmid, source_node, method, vm_id, source_identity)
                 values ($1, $2, 9001, 'node-1', 'full_clone', $3, $4)")
        .bind(adoption).bind(project).bind(vm).bind(format!("{SOURCE}:{DIGEST}"))
        .execute(pool).await.unwrap();
    Some((test, db, adoption, vm))
}

pub(super) async fn proxmox(adoption: Uuid) -> (Fake, Value) {
    let pve = Fake::start().await;
    pve.pool(&[9001])
        .vm(9001, None, true)
        .vm(10001, None, false)
        .on(
            "GET",
            "/nodes/node-1/qemu/9001/config?current=1",
            json!({
                "smbios1": format!("uuid={SOURCE}"), "digest": DIGEST,
                "scsi0": "local:vm-9001-disk-0,size=20G",
                "net0": "virtio=02:00:00:00:00:01,bridge=old",
            }),
        )
        .on(
            "GET",
            "/cluster/status",
            json!([{"type":"cluster", "quorate":1}]),
        )
        .on("GET", "/cluster/nextid", json!(10001))
        .on("POST", SOURCE_CLONE, json!(TASK))
        .on("PUT", COPY_CONFIG, json!(null));
    let copy = json!({
        "name": format!("adoption-{adoption}"), "description": format!("nephos-adoption:{adoption}"),
        "smbios1": format!("uuid={COPY}"), "vmgenid": GENID, "digest": DIGEST,
        "scsi0": "local:vm-10001-disk-0,size=20G", "tags": "existing",
        "net0": "virtio=02:00:00:00:00:02,bridge=old", "ipconfig0": "ip=10.10.40.100/24",
    });
    (pve, copy)
}

async fn ready_to_configure(ctx: &VmCtx, pve: &Fake, adoption: Uuid, vm: Uuid, copy: &Value) {
    assert_eq!(
        VmProvider::prepare_adoption(ctx, adoption).await.unwrap(),
        progress(0, "reserve")
    );
    assert!(pve.mutations().is_empty());
    assert!(matches!(
        VmProvider::prepare_adoption(ctx, adoption).await.unwrap(),
        Outcome::Wait(..)
    ));
    let task_path = format!("/nodes/node-1/tasks/{TASK}/status");
    pve.on("GET", &task_path, json!({"status":"running"}));
    assert!(matches!(
        VmProvider::prepare_adoption(ctx, adoption).await.unwrap(),
        Outcome::Wait(..)
    ));
    let checkpoint: (String, String) = sqlx::query_as(
        "select host(private_ip), pve_task_upid from virtual_machines where id = $1",
    )
    .bind(vm)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(checkpoint, ("10.10.40.3".into(), TASK.into()));
    pve.pool(&[9001, 10001])
        .on(
            "GET",
            &task_path,
            json!({"status":"stopped","exitstatus":"OK"}),
        )
        .on("GET", &format!("{COPY_CONFIG}?current=1"), copy.clone());
    assert_eq!(
        VmProvider::prepare_adoption(ctx, adoption).await.unwrap(),
        progress(1, "full_clone")
    );
    assert_eq!(
        identity(&ctx.pool, adoption).await,
        (COPY.into(), GENID.into())
    );
    let writes = pve.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "POST");
    assert_eq!(writes[0].path, SOURCE_CLONE);
}

fn progress(seq: u32, name: &'static str) -> Outcome {
    Outcome::Progress(Step {
        seq,
        name,
        outcome: StepOutcome::Ok,
    })
}

async fn identity(pool: &PgPool, id: Uuid) -> (String, String) {
    sqlx::query_as("select copy_smbios_uuid, copy_vmgenid from adoptions where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn retries_keep_the_reservation_task_and_identity_and_prepare_only_the_copy() {
    let Some((_test, db, adoption, vm)) = fixture().await else {
        return;
    };
    let (pve, copy) = proxmox(adoption).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    ready_to_configure(&ctx, &pve, adoption, vm, &copy).await;
    let mut configured = copy.clone();
    configured["name"] = json!("new-guest");
    configured["net0"] = json!("virtio=02:00:00:00:00:0A,bridge=vnet1,link_down=1");
    configured.as_object_mut().unwrap().remove("ipconfig0");
    pve.on_seq(
        "GET",
        &format!("{COPY_CONFIG}?current=1"),
        vec![copy, configured],
    );
    assert_eq!(
        VmProvider::prepare_adoption(&ctx, adoption).await.unwrap(),
        progress(2, "configure")
    );

    // Replay the configure checkpoint as if Proxmox committed but Postgres did not.
    sqlx::query("update adoptions set status = 'copying' where id = $1")
        .bind(adoption)
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(
        VmProvider::prepare_adoption(&ctx, adoption).await.unwrap(),
        progress(2, "configure")
    );
    assert_eq!(
        VmProvider::prepare_adoption(&ctx, adoption).await.unwrap(),
        Outcome::Done
    );
    let state: (String, String, String, String) = sqlx::query_as(
        "select a.status::text, v.power_state::text, host(v.private_ip), v.pve_task_upid
         from adoptions a join virtual_machines v on v.id = a.vm_id where a.id = $1",
    )
    .bind(adoption)
    .fetch_one(&ctx.pool)
    .await
    .unwrap();
    assert_eq!(
        state,
        (
            "awaiting_confirm".into(),
            "stopped".into(),
            "10.10.40.3".into(),
            TASK.into()
        )
    );
    let writes = pve.mutations();
    assert_eq!(writes.len(), 2);
    for write in &writes[1..] {
        assert_eq!(write.method, "PUT");
        assert_eq!(write.path, COPY_CONFIG);
        assert!(write.body.contains(DIGEST));
        assert!(!write.body.contains("scsi0"));
    }
    assert!(writes[1].body.contains("bridge%3Dvnet1"));
    assert!(!writes[1].body.contains("description"));
    assert!(!writes[1].body.contains("nephos-managed"));
}

#[tokio::test]
async fn device_and_identity_refusals_send_no_writes_and_preserve_the_checkpoint() {
    let Some((_test, db, adoption, vm)) = fixture().await else {
        return;
    };
    let (pve, copy) = proxmox(adoption).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    ready_to_configure(&ctx, &pve, adoption, vm, &copy).await;
    let mut missing_disk = copy.clone();
    missing_disk.as_object_mut().unwrap().remove("scsi0");
    let mut replacement = copy;
    replacement["vmgenid"] = json!(SOURCE);
    for invalid in [missing_disk, replacement] {
        pve.on("GET", &format!("{COPY_CONFIG}?current=1"), invalid);
        assert!(VmProvider::prepare_adoption(&ctx, adoption).await.is_err());
        assert_eq!(pve.mutations().len(), 1, "{:?}", pve.requests());
        assert_eq!(
            identity(&ctx.pool, adoption).await,
            (COPY.into(), GENID.into())
        );
    }
    let status: String = sqlx::query_scalar("select status::text from adoptions where id = $1")
        .bind(adoption)
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(status, "copying");
    sqlx::query(
        "update adoptions set status = 'awaiting_confirm', copy_smbios_uuid = null, copy_vmgenid = null where id = $1",
    ).bind(adoption).execute(&ctx.pool).await.unwrap();
    assert!(VmProvider::prepare_adoption(&ctx, adoption).await.is_err());
    assert_eq!(pve.mutations().len(), 1);
}

#[tokio::test]
async fn uncertain_clone_submission_does_not_submit_again() {
    let Some((_test, db, adoption, _vm)) = fixture().await else {
        return;
    };
    let (pve, _) = proxmox(adoption).await;
    pve.on_status("POST", SOURCE_CLONE, 502, json!({}));
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    assert_eq!(
        VmProvider::prepare_adoption(&ctx, adoption).await.unwrap(),
        progress(0, "reserve")
    );
    for _ in 0..2 {
        assert!(VmProvider::prepare_adoption(&ctx, adoption).await.is_err());
    }
    let writes = pve.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, SOURCE_CLONE);
}

#[tokio::test]
async fn ordinary_reconcile_preserves_an_image_less_adoption() {
    use nephos_core::{ids::ResourceId, kinds::Kind, provider::Provider};

    let Some((_test, db, adoption, vm)) = fixture().await else {
        return;
    };
    sqlx::query("update adoptions set status = 'confirmed' where id = $1")
        .bind(adoption)
        .execute(db.pool())
        .await
        .unwrap();
    let (pve, _) = proxmox(adoption).await;
    let ctx = VmCtx::new(db.pool().clone(), pve.client());
    let row = row::load(db.pool(), vm).await.unwrap().unwrap();
    let mut resource = Resource::new(
        ResourceId::from_uuid(vm),
        row.spec.project_id,
        Kind::Vm,
        row.name,
        None,
        row.spec,
        row.status,
        None,
        OffsetDateTime::now_utc(),
    )
    .unwrap();
    let outcome = VmProvider.reconcile(&ctx, &mut resource).await;
    assert!(matches!(outcome, Outcome::Failed(error)
        if error.reason == "spec changes to adopted Virtual Machines are unavailable"));
    assert!(pve.mutations().is_empty());
}
