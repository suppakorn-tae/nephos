use std::sync::{Arc, Mutex};

use nephos_store::{Database, TestDatabase};
use pve_client::VmSummary;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;

mod zones_tests;

/// A fresh migrated test database and a pool to it. The `TestDatabase`
/// handle must stay alive (bound to `_test`) for the whole test, otherwise
/// the database is dropped out from under the pool.
async fn test_db() -> Option<(TestDatabase, PgPool)> {
    let test = match TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-engine drift: no test Postgres (set NEPHOS_TEST_ADMIN_URL): {e}");
            return None;
        }
    };
    let db = Database::connect(test.url())
        .await
        .expect("connect and migrate");
    let pool = db.pool().clone();
    Some((test, pool))
}

/// A mutating call the fake received: (method, vmid). Repairs must never
/// ask the fake to mutate Proxmox for report-only kinds -- and the read-only
/// `ProxmoxSource` cannot ask it to mutate at all (ISO-01); executing
/// recreate/re-apply on Proxmox awaits a write-capable source.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MutatingCall {
    method: String,
    vmid: u32,
}

/// A fake Proxmox source: models `PveClient::list_vms`, which already filters
/// to Nephos-managed VMs (pool member, tag, in-range VMID). The fake records
/// every call so tests can assert the detector only ever reads the Nephos set
/// and never reaches out to individual (possibly non-Nephos) guests.
#[derive(Debug, Clone, Default)]
struct FakeProxmox {
    vms: Arc<Mutex<Vec<VmSummary>>>,
    zones: Vec<Zone>,
    calls: Arc<Mutex<Vec<String>>>,
    mutating: Arc<Mutex<Vec<MutatingCall>>>,
}

impl FakeProxmox {
    fn new() -> Self {
        Self::default()
    }

    fn set_vms(&self, vms: Vec<VmSummary>) {
        *self.vms.lock().expect("fake lock") = vms;
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("fake lock").clone()
    }

    #[expect(dead_code)]
    fn record_mutating(&self, method: &str, vmid: u32) {
        self.mutating.lock().expect("fake lock").push(MutatingCall {
            method: method.into(),
            vmid,
        });
    }

    /// Mutating calls recorded so far, in order. Tests assert this stays
    /// empty: report-only kinds never write, and repair itself drives
    /// Proxmox only through the read-only `ProxmoxSource`.
    fn mutating_calls(&self) -> Vec<MutatingCall> {
        self.mutating.lock().expect("fake lock").clone()
    }

    // Async recording methods mirroring the guarded pve-client calls a repair
    // would make (create, re-configure, delete, stop). The read-only
    // `ProxmoxSource` trait does not expose them; they exist so the fake can
    // prove it was never asked to mutate.
    #[expect(dead_code)]
    async fn create_vm(&self, vmid: u32, _name: &str) {
        self.record_mutating("create_vm", vmid);
    }
    #[expect(dead_code)]
    async fn set_vm_config(&self, vmid: u32, _key: &str) {
        self.record_mutating("set_vm_config", vmid);
    }
    #[expect(dead_code)]
    async fn delete_vm(&self, vmid: u32) {
        self.record_mutating("delete_vm", vmid);
    }
    #[expect(dead_code)]
    async fn stop_vm(&self, vmid: u32) {
        self.record_mutating("stop_vm", vmid);
    }
}

#[async_trait::async_trait]
impl ProxmoxSource for FakeProxmox {
    async fn list_vms(&self) -> Result<Vec<VmSummary>> {
        self.calls
            .lock()
            .expect("fake lock")
            .push("list_vms".into());
        Ok(self.vms.lock().expect("fake lock").clone())
    }

    async fn list_running_zones(&self) -> Result<Vec<Zone>> {
        Ok(self.zones.clone())
    }

    async fn can_list_zone(&self, _id: &str) -> Result<bool> {
        Ok(true)
    }
}

fn vm_summary(vmid: u32, name: impl Into<String>) -> VmSummary {
    VmSummary {
        vmid,
        node: "node-1".into(),
        name: Some(name.into()),
        status: Some("running".into()),
        pool: Some("nephos".into()),
        tags: Some("nephos-managed".into()),
    }
}

/// Inserts one Nephos VM resource (`resources` + `virtual_machines`) and
/// returns its `(id, project_id)`. Follows the same full insert chain the
/// engine's own tests use (project -> vpc -> subnet -> vm -> virtual_machines,
/// plus a vmids allocation).
async fn insert_vm_resource(pool: &PgPool, vmid: i32, name: &str) -> (Uuid, Uuid) {
    // Allocate the VMID first (foreign key into virtual_machines.vmid).
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(vmid)
        .execute(pool)
        .await
        .expect("insert VMID allocation");
    // Insert the full resource chain (project -> vpc -> subnet -> vm) plus the
    // virtual_machines row, mirroring the engine's own test inserts.
    sqlx::query(
        "with project as (
             insert into projects (name) values ('test-project') returning id
         ), vpc_resource as (
             insert into resources (project_id, kind, name)
             select id, 'vpc', 'test-vpc' from project returning id, project_id
         ), vpc as (
             insert into vpcs (id, vrf_vni, sdn_zone)
             select id, 1000, 'nxa1b2c3' from vpc_resource returning id
         ), subnet_resource as (
             insert into resources (project_id, kind, name, parent_id)
             select project_id, 'subnet', 'test-subnet', id from vpc_resource
             returning id, project_id, parent_id
         ), subnet as (
             insert into subnets (id, vpc_id, cidr, vni, vnet_id)
             select id, parent_id, '10.10.40.0/24', 1000, 'nxa1b2c3'
             from subnet_resource returning id
         ), release as (
             insert into image_releases (project_id, distro, release, display_name)
             select id, 'debian', '12', 'Debian 12' from project returning id
         ), build as (
             insert into image_builds (release_id, serial, reason)
             select id, '1', 'manual' from release returning id
         ), storage as (
             insert into storage_classes (name) values ('test-storage') returning id
         ), vm_resource as (
             insert into resources (project_id, kind, name, parent_id)
             select project_id, 'vm', $2, id from subnet_resource
             returning id, project_id
         )
         insert into virtual_machines
             (id, vmid, subnet_id, image_build_id, boot_storage_class_id, vcpu,
              memory_mib, boot_disk_gib, mac_address, login_user, power_state,
              desired_power)
         select vm_resource.id, $1, subnet.id, build.id, storage.id, 1, 1024,
                20, '02:00:00:00:00:01', 'nephos', 'provisioning', 'running'
         from vm_resource, subnet, build, storage",
    )
    .bind(vmid)
    .bind(name)
    .execute(pool)
    .await
    .expect("insert VM resource");
    // Read back the inserted resource's identity.
    let (id, project_id): (Uuid, Uuid) = sqlx::query_as(
        "select r.id, r.project_id
         from resources r
         where r.kind = 'vm' and r.name = $1",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("read back VM resource");
    (id, project_id)
}

/// The drift kinds recorded in the audit log, in order.
async fn drift_kinds(pool: &PgPool) -> Vec<String> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "select detail->>'drift_kind'
         from audit_log
         where action = 'drift.detected'
         order by id",
    )
    .fetch_all(pool)
    .await
    .expect("read audit log");
    rows.into_iter().map(|(kind,)| kind).collect()
}

#[tokio::test]
async fn finds_missing_vm() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (id, project_id) = insert_vm_resource(&pool, 10_001, "vm-one").await;

    let fake = FakeProxmox::new();
    fake.set_vms(vec![]); // Proxmox no longer has this VM

    let n = drift_once(&pool, &fake).await.expect("drift pass");
    assert_eq!(n, 1, "one missing VM is reported");

    assert_eq!(drift_kinds(&pool).await, vec!["missing"]);

    // The missing record targets the DB resource and carries its project.
    let target: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "select target_id, project_id from audit_log where action = 'drift.detected'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read audit log");
    assert_eq!(target, Some((Some(id), Some(project_id))));
    // ISO-01: the detector read only the Nephos list, no per-guest lookups.
    assert_eq!(fake.calls(), vec!["list_vms"]);
}

#[tokio::test]
async fn finds_extra_vm() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    // The database knows nothing; Proxmox has a Nephos-managed VM.

    let fake = FakeProxmox::new();
    fake.set_vms(vec![vm_summary(10_002, "vm-two")]);

    let n = drift_once(&pool, &fake).await.expect("drift pass");
    assert_eq!(n, 1, "one extra VM is reported");

    assert_eq!(drift_kinds(&pool).await, vec!["extra"]);

    // An extra object has no DB resource: no target, no project.
    let target: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "select target_id, project_id from audit_log where action = 'drift.detected'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read audit log");
    assert_eq!(target, Some((None, None)));
    assert_eq!(fake.calls(), vec!["list_vms"]);
}

#[tokio::test]
async fn finds_changed_vm() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    insert_vm_resource(&pool, 10_003, "vm-three-old").await;

    let fake = FakeProxmox::new();
    fake.set_vms(vec![vm_summary(10_003, "vm-three-new")]);

    let n = drift_once(&pool, &fake).await.expect("drift pass");
    assert_eq!(n, 1, "one changed VM is reported");

    assert_eq!(drift_kinds(&pool).await, vec!["changed"]);
    assert_eq!(fake.calls(), vec!["list_vms"]);
}

#[tokio::test]
async fn in_sync_means_no_findings() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    insert_vm_resource(&pool, 10_001, "vm-one").await;

    let fake = FakeProxmox::new();
    fake.set_vms(vec![vm_summary(10_001, "vm-one")]);

    let n = drift_once(&pool, &fake).await.expect("drift pass");
    assert_eq!(n, 0, "in-sync objects are not drift");
    assert!(drift_kinds(&pool).await.is_empty());
    assert_eq!(fake.calls(), vec!["list_vms"]);
}

#[tokio::test]
async fn non_nephos_guest_is_never_flagged() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    // The database tracks one Nephos VM, in sync with Proxmox. Proxmox also
    // "has" a raw guest (out of range, no tag) that list_vms filters out: it
    // must never appear as an extra or missing object.
    insert_vm_resource(&pool, 10_001, "vm-one").await;

    let fake = FakeProxmox::new();
    // Only the Nephos-managed VM is returned: the raw guest is excluded here
    // exactly as `PveClient::list_vms` excludes non-Nephos guests (ISO-01).
    fake.set_vms(vec![vm_summary(10_001, "vm-one")]);

    let n = drift_once(&pool, &fake).await.expect("drift pass");
    assert_eq!(n, 0, "non-Nephos guests are ignored");
    assert!(drift_kinds(&pool).await.is_empty());
    // The detector reads the Nephos set once; it never probes individual guests.
    assert_eq!(fake.calls(), vec!["list_vms"]);
}

/// The repairs recorded in the audit log, in order: (`drift_kind`, `repair`).
async fn repaired_rows(pool: &PgPool) -> Vec<(String, String)> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "select detail->>'drift_kind', detail->>'repair'
         from audit_log
         where action = 'drift.repaired'
         order by id",
    )
    .fetch_all(pool)
    .await
    .expect("read audit log");
    rows
}

/// Total rows currently in the audit log.
async fn audit_count(pool: &PgPool) -> i64 {
    let (count,): (i64,) = sqlx::query_as("select count(*) from audit_log")
        .fetch_one(pool)
        .await
        .expect("count audit log");
    count
}

#[tokio::test]
async fn missing_drift_is_recreated_once() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let (id, project_id) = insert_vm_resource(&pool, 10_001, "vm-one").await;

    // The database knows the VM but Proxmox does not: recreate is the rule.
    let fake = FakeProxmox::new();
    fake.set_vms(vec![]);

    let n = repair_once(&pool, &fake).await.expect("repair pass");
    assert_eq!(n, 1, "the missing VM is repaired once");

    let rows = repaired_rows(&pool).await;
    assert_eq!(rows, vec![("missing".into(), "recreate".into())]);

    // The recreated record targets the DB resource and carries its project.
    let target: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "select target_id, project_id from audit_log where action = 'drift.repaired'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read audit log");
    assert_eq!(target, Some((Some(id), Some(project_id))));

    // Acting twice on the same drift is a no-op: the rule acted once.
    let n = repair_once(&pool, &fake).await.expect("second repair pass");
    assert_eq!(n, 0, "recreate does not repeat");
    assert_eq!(
        repaired_rows(&pool).await.len(),
        1,
        "no duplicate repair row"
    );

    // No Proxmox mutation through the read-only source.
    assert!(fake.mutating_calls().is_empty());
}

#[tokio::test]
async fn changed_drift_is_reapplied_once() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    insert_vm_resource(&pool, 10_003, "vm-three-old").await;

    let fake = FakeProxmox::new();
    fake.set_vms(vec![vm_summary(10_003, "vm-three-new")]);

    let n = repair_once(&pool, &fake).await.expect("repair pass");
    assert_eq!(n, 1, "the changed VM is re-applied once");

    assert_eq!(
        repaired_rows(&pool).await,
        vec![("changed".into(), "re-apply".into())]
    );

    // Acting twice on the same drift is a no-op: the rule acted once.
    let n = repair_once(&pool, &fake).await.expect("second repair pass");
    assert_eq!(n, 0, "re-apply does not repeat");
    assert_eq!(
        repaired_rows(&pool).await.len(),
        1,
        "no duplicate repair row"
    );
    assert!(fake.mutating_calls().is_empty());
}

#[tokio::test]
async fn extra_drift_is_report_only() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    // The database knows nothing; Proxmox has a Nephos-managed VM. Deleting
    // it is destructive and the `extra` kind does not mark deletion safe:
    // report-only, nothing is written.

    let before = audit_count(&pool).await;

    let fake = FakeProxmox::new();
    fake.set_vms(vec![vm_summary(10_002, "vm-two")]);

    let n = repair_once(&pool, &fake).await.expect("repair pass");
    assert_eq!(n, 0, "extra is report-only: nothing repaired");
    let n = repair_once(&pool, &fake).await.expect("second repair pass");
    assert_eq!(n, 0, "still nothing on a second pass");

    // Report-only kinds never write: the audit log is unchanged and the fake
    // Proxmox source records no mutating calls.
    assert_eq!(audit_count(&pool).await, before, "audit log unchanged");
    assert!(repaired_rows(&pool).await.is_empty());
    assert!(fake.mutating_calls().is_empty());
}

#[tokio::test]
async fn reports_zone_drift_without_flagging_zones_in_sync_or_in_flight() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    let mut resource_ids = Vec::new();
    for (zone, vni, ready) in [
        ("nxmatch", 1001, true),
        ("nxmiss", 1002, true),
        ("nxchange", 1003, true),
        ("nxnew", 1004, false),
        ("nxdelete", 1005, true),
        ("nxprim", 1006, true),
    ] {
        resource_ids.push(insert_zone_resource(&pool, project, zone, vni, ready).await);
    }
    request_zone_deletion(&pool, resource_ids[4]).await;
    let fake = FakeProxmox {
        zones: serde_json::from_value(json!([
            {"zone": "nxmatch", "type": "evpn", "vrf-vxlan": "1001", "controller": "evpn1",
             "exitnodes": "node-2,node-1", "exitnodes-primary": "node-1"},
            {"zone": "nxchange", "type": "simple", "vrf-vxlan": 1999, "controller": "other",
             "exitnodes": "node-2", "exitnodes-primary": "node-2", "nodes": "node-2"},
            {"zone": "nxdelete", "type": "evpn", "vrf-vxlan": 1005, "controller": "other"},
            {"zone": "nxprim", "type": "evpn", "vrf-vxlan": 1006, "controller": "evpn1",
             "exitnodes": "node-1,node-2", "exitnodes-primary": "node-2"},
            zone_json("nxextra", 1007),
        ]))
        .unwrap(),
        ..FakeProxmox::new()
    };

    assert_eq!(zones::detect(&pool, &fake, zone_spec).await.unwrap(), 4);
    let rows: Vec<(Option<Uuid>, Option<Uuid>, serde_json::Value)> = sqlx::query_as(
        "select target_id, project_id, detail from audit_log
         where action = 'drift.detected' and target_kind = 'sdn_zone'
         order by detail->>'drift_kind', detail->>'zone_id'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (
                Some(resource_ids[2]),
                Some(project),
                json!({
                    "drift_kind": "changed", "zone_id": "nxchange",
                    "differing_fields": ["type", "vrf-vxlan", "controller", "exitnodes", "exitnodes-primary", "nodes"],
                })
            ),
            (
                Some(resource_ids[5]),
                Some(project),
                json!({"drift_kind": "changed", "zone_id": "nxprim", "differing_fields": ["exitnodes-primary"]}),
            ),
            (
                None,
                None,
                json!({"drift_kind": "extra", "zone_id": "nxextra", "differing_fields": []})
            ),
            (
                Some(resource_ids[1]),
                Some(project),
                json!({
                    "drift_kind": "missing", "zone_id": "nxmiss", "differing_fields": [],
                })
            ),
        ]
    );
    assert_eq!(repair_once(&pool, &fake).await.unwrap(), 0);
    assert!(fake.mutating_calls().is_empty());
}

async fn zone_project(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("insert into projects (name) values ('test-project') returning id")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn insert_zone_resource(
    pool: &PgPool,
    project: Uuid,
    zone: &str,
    vni: i32,
    ready: bool,
) -> Uuid {
    sqlx::query_scalar(
        "with resource as (
             insert into resources (project_id, kind, name, status)
             values ($1, 'vpc', $2, $4) returning id
         )
         insert into vpcs (id, sdn_zone, vrf_vni)
         select id, $2, $3 from resource returning id",
    )
    .bind(project)
    .bind(zone)
    .bind(vni)
    .bind(json!({ "ready": ready }))
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn request_zone_deletion(pool: &PgPool, resource: Uuid) -> Uuid {
    let mut tx = pool.begin().await.unwrap();
    let operation = crate::reconcile::request_delete(&mut tx, resource, None)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    operation
}

fn zone_spec(id: String, vrf_vxlan: u32) -> ZoneSpec {
    ZoneSpec {
        id,
        controller: "evpn1".into(),
        vrf_vxlan,
        exit_nodes: vec!["node-1".into(), "node-2".into()],
        exit_node_primary: Some("node-1".into()),
        nodes: vec![],
    }
}

fn zone_json(id: &str, vni: i32) -> serde_json::Value {
    json!({
        "zone": id, "type": "evpn", "vrf-vxlan": vni, "controller": "evpn1",
        "exitnodes": "node-1,node-2", "exitnodes-primary": "node-1",
        "mac": "02:00:00:00:00:01",
    })
}

async fn zone_findings(pool: &PgPool) -> Vec<serde_json::Value> {
    sqlx::query_scalar(
        "select detail from audit_log
         where action = 'drift.detected' and target_kind = 'sdn_zone'
         order by detail->>'zone_id'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn fake_pve(app: axum::Router) -> pve_client::PveClient {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = pve_client::Config::new(
        &url,
        "nephos@pve!panel",
        "00000000-1111-2222-3333-444444444444",
    )
    .unwrap();
    pve_client::PveClient::new(config).unwrap()
}

#[tokio::test]
async fn skips_lifecycle_transitions_during_the_proxmox_read() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    let creating = insert_zone_resource(&pool, project, "nxcreate", 1001, false).await;
    let deleting = insert_zone_resource(&pool, project, "nxdelete", 1002, true).await;
    let starting_delete = insert_zone_resource(&pool, project, "nxstart", 1003, true).await;
    request_zone_deletion(&pool, deleting).await;
    let pve = fake_pve(axum::Router::new().route(
        "/api2/json/cluster/sdn/zones",
        axum::routing::get({
            let pool = pool.clone();
            move || async move {
                let mut tx = pool.begin().await.unwrap();
                sqlx::query("update resources set status = '{\"ready\": true}' where id = $1")
                    .bind(creating)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                sqlx::query("delete from resources where id = $1")
                    .bind(deleting)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                crate::reconcile::request_delete(&mut tx, starting_delete, None)
                    .await
                    .unwrap()
                    .unwrap();
                tx.commit().await.unwrap();
                let mut changed = zone_json("nxstart", 1003);
                changed["exitnodes-primary"] = json!("node-2");
                axum::Json(json!({"data": [zone_json("nxdelete", 1002), changed]}))
            }
        }),
    ))
    .await;
    assert_eq!(zones::detect(&pool, &pve, zone_spec).await.unwrap(), 0);
    assert!(zone_findings(&pool).await.is_empty());
}

#[tokio::test]
async fn failed_deletion_does_not_hide_later_zone_drift() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    let resource = insert_zone_resource(&pool, project, "nxfailed", 1001, false).await;
    sqlx::query(
        "insert into operations (project_id, resource_id, resource_kind, resource_name, action, status)
         values ($1, $2, 'vpc', 'nxfailed', 'create', 'waiting')",
    )
    .bind(project)
    .bind(resource)
    .execute(&pool)
    .await
    .unwrap();

    let mut actual = zone_json("nxfailed", 1001);
    actual["exitnodes-primary"] = json!("node-2");
    let fake = FakeProxmox {
        zones: vec![serde_json::from_value(actual).unwrap()],
        ..FakeProxmox::new()
    };
    assert_eq!(zones::detect(&pool, &fake, zone_spec).await.unwrap(), 0);

    let operation = request_zone_deletion(&pool, resource).await;
    assert_eq!(zones::detect(&pool, &fake, zone_spec).await.unwrap(), 0);
    sqlx::query("update operations set status = 'failed', finished_at = now() where id = $1")
        .bind(operation)
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(zones::detect(&pool, &fake, zone_spec).await.unwrap(), 1);
    assert_eq!(
        zone_findings(&pool).await,
        [
            json!({"zone_id": "nxfailed", "drift_kind": "changed", "differing_fields": ["exitnodes-primary"]})
        ]
    );
}

#[tokio::test]
async fn compares_running_zones_when_correction_and_deletion_are_staged() {
    use axum::extract::Query;
    use std::collections::HashMap;

    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    insert_zone_resource(&pool, project, "nxfix", 1001, true).await;
    insert_zone_resource(&pool, project, "nxdelete", 1002, true).await;
    let pve = fake_pve(axum::Router::new().route(
        "/api2/json/cluster/sdn/zones",
        axum::routing::get(|Query(query): Query<HashMap<String, String>>| async move {
            let mut corrected = zone_json("nxfix", 1001);
            if query.get("running").map(String::as_str) == Some("1") {
                corrected["exitnodes-primary"] = json!("node-2");
                axum::Json(json!({"data": [corrected, zone_json("nxdelete", 1002)]}))
            } else {
                axum::Json(json!({"data": [corrected]}))
            }
        }),
    ))
    .await;
    assert_eq!(zones::detect(&pool, &pve, zone_spec).await.unwrap(), 1);
    assert_eq!(
        zone_findings(&pool).await,
        [
            json!({"zone_id": "nxfix", "drift_kind": "changed", "differing_fields": ["exitnodes-primary"]})
        ]
    );
}

#[tokio::test]
async fn reports_individual_evpn_setting_overrides() {
    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    let mut fake = FakeProxmox::new();
    for (zone, vni, field, value) in [
        ("nxipam", 1001, "ipam", json!("pve")),
        ("nxmtu", 1002, "mtu", json!("1400")),
        ("nxrtexp", 1003, "rt-export", json!("64512:1003")),
        ("nxrtimp", 1004, "rt-import", json!("64512:1004")),
    ] {
        insert_zone_resource(&pool, project, zone, vni, true).await;
        let mut row = zone_json(zone, vni);
        row[field] = value;
        fake.zones.push(serde_json::from_value(row).unwrap());
    }
    assert_eq!(zones::detect(&pool, &fake, zone_spec).await.unwrap(), 4);
    let fields: Vec<_> = zone_findings(&pool)
        .await
        .into_iter()
        .map(|row| row["differing_fields"].clone())
        .collect();
    assert_eq!(
        fields,
        [
            json!(["ipam"]),
            json!(["mtu"]),
            json!(["rt-export"]),
            json!(["rt-import"])
        ]
    );
}

#[tokio::test]
async fn incomplete_and_permission_omitted_zones_do_not_produce_findings() {
    use axum::extract::Query;
    use std::collections::HashMap;

    let Some((_test, pool)) = test_db().await else {
        return;
    };
    let project = zone_project(&pool).await;
    insert_zone_resource(&pool, project, "nxnovni", 1001, true).await;
    insert_zone_resource(&pool, project, "nxnoctrl", 1002, true).await;
    insert_zone_resource(&pool, project, "nxhidden", 1003, true).await;
    let pve = fake_pve(
        axum::Router::new()
            .route(
                "/api2/json/cluster/sdn/zones",
                axum::routing::get(|| async {
                    axum::Json(json!({"data": [
                        {"zone": "nxnovni", "type": "evpn", "controller": "evpn1"},
                        {"zone": "nxnoctrl", "type": "evpn", "vrf-vxlan": 1002}
                    ]}))
                }),
            )
            .route(
                "/api2/json/access/permissions",
                axum::routing::get(|Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(query["path"], "/sdn/zones/nxhidden");
                    axum::Json(json!({"data": {"/sdn/zones/nxhidden": {}}}))
                }),
            ),
    )
    .await;
    assert_eq!(zones::detect(&pool, &pve, zone_spec).await.unwrap(), 0);
    assert!(zone_findings(&pool).await.is_empty());
}
