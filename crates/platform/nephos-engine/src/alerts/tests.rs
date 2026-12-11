//! Alert check tests with a fake metrics source (MON-05): each rule raises
//! once and resolves when clear.

use super::*;
use async_trait::async_trait;
use nephos_store::{Database, TestDatabase};
use pve_client::{
    AgentFilesystem, RrdConsolidation, RrdPoint, RrdTimeframe, VmSummary, VolumeOwner,
};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;
use uuid::Uuid;

async fn test_db() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(test) => test,
        Err(error) => {
            eprintln!("nephos-engine alerts: no test Postgres: {error}");
            return None;
        }
    };
    let db = Database::connect(test.url())
        .await
        .expect("connect and migrate");
    Some((test, db))
}

/// A fake, read-only metrics source following the drift detector's fake
/// pattern: every call is recorded and the returned data is injected.
#[derive(Clone, Debug, Default)]
struct FakeMetrics {
    vms: Arc<Mutex<Vec<VmSummary>>>,
    filesystems: Arc<Mutex<Vec<AgentFilesystem>>>,
    rrd_points: Arc<Mutex<Vec<RrdPoint>>>,
    volume_disk_exists: Arc<Mutex<bool>>,
}

impl FakeMetrics {
    fn new() -> Self {
        Self::default()
    }

    fn set_vms(&self, vms: Vec<VmSummary>) {
        *self.vms.lock().expect("fake lock") = vms;
    }

    fn set_filesystems(&self, fss: Vec<AgentFilesystem>) {
        *self.filesystems.lock().expect("fake lock") = fss;
    }

    fn set_rrd_points(&self, points: Vec<RrdPoint>) {
        *self.rrd_points.lock().expect("fake lock") = points;
    }

    fn set_volume_disk_exists(&self, exists: bool) {
        *self.volume_disk_exists.lock().expect("fake lock") = exists;
    }
}

#[async_trait]
impl MetricsSource for FakeMetrics {
    async fn list_vms(&self) -> Result<Vec<VmSummary>> {
        Ok(self.vms.lock().expect("fake lock").clone())
    }

    async fn agent_filesystems(&self, _vmid: u32) -> Result<Vec<AgentFilesystem>> {
        Ok(self.filesystems.lock().expect("fake lock").clone())
    }

    async fn vm_rrddata(
        &self,
        _vmid: u32,
        _timeframe: RrdTimeframe,
        _cf: Option<RrdConsolidation>,
    ) -> Result<Vec<RrdPoint>> {
        Ok(self.rrd_points.lock().expect("fake lock").clone())
    }

    async fn volume_disk_exists(&self, _owner: &VolumeOwner) -> Result<bool> {
        Ok(*self.volume_disk_exists.lock().expect("fake lock"))
    }
}

fn vm_summary(vmid: u32, status: impl Into<String>) -> VmSummary {
    VmSummary {
        vmid,
        node: "node-1".into(),
        name: Some(format!("vm-{vmid}")),
        status: Some(status.into()),
        pool: Some("nephos".into()),
        tags: Some("nephos-managed".into()),
    }
}

/// The open alert for `resource_id` and `alert_type`, if any: `(id, resolved_at)`.
async fn open_alert(
    pool: &PgPool,
    resource_id: Uuid,
    alert_type: &str,
) -> Option<(Uuid, Option<OffsetDateTime>)> {
    sqlx::query_as("select id, resolved_at from alerts where resource_id = $1 and alert_type = $2")
        .bind(resource_id)
        .bind(alert_type)
        .fetch_optional(pool)
        .await
        .expect("read alert")
}

/// Number of open alerts for `resource_id` and `alert_type`.
async fn open_alert_count(pool: &PgPool, resource_id: Uuid, alert_type: &str) -> i64 {
    sqlx::query_scalar(
        "select count(*) from alerts where resource_id = $1 and alert_type = $2 and resolved_at is null",
    )
    .bind(resource_id)
    .bind(alert_type)
    .fetch_one(pool)
    .await
    .expect("count open alerts")
}

/// Inserts one Nephos VM resource (`resources` + `virtual_machines`) with
/// `desired_power = 'running'` and returns its `(id, project_id)`. Mirrors the
/// engine's own test insert chain.
async fn insert_vm_resource(pool: &PgPool, vmid: i32, name: &str) -> (Uuid, Uuid) {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(vmid)
        .execute(pool)
        .await
        .expect("insert VMID allocation");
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
             select id, parent_id, '10.10.40.0/24', 1000, 'nxa1b2c3' from subnet_resource returning id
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

/// CPU RRD samples spread over the last `count` minutes, all at `cpu` usage.
fn sustained_cpu_points(cpu: f64, count: i64) -> Vec<RrdPoint> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    (0..count)
        .map(|i| RrdPoint {
            time: now - (count - i - 1) * 60,
            cpu: Some(cpu),
            ..Default::default()
        })
        .collect()
}

/// Rule 1: a VM desired to run but stopped in Proxmox raises `vm_stopped`
/// once, then resolves when it runs again.
#[tokio::test]
async fn vm_stopped_raises_once_and_resolves() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _project_id) = insert_vm_resource(pool, 10_001, "vm-stopped").await;

    let fake = FakeMetrics::new();
    fake.set_vms(vec![vm_summary(10_001, "stopped")]);

    let raised = check_once(pool, &fake).await.expect("first check");
    assert_eq!(raised, 1, "one vm_stopped alert is raised");
    assert_eq!(open_alert_count(pool, id, "vm_stopped").await, 1);

    // Still stopped: the store deduplicates, no second alert.
    let raised = check_once(pool, &fake).await.expect("second check");
    assert_eq!(raised, 1, "create is idempotent while open");
    assert_eq!(
        open_alert_count(pool, id, "vm_stopped").await,
        1,
        "no duplicate alert"
    );

    // Runs again: the alert resolves.
    fake.set_vms(vec![vm_summary(10_001, "running")]);
    check_once(pool, &fake).await.expect("third check");
    let alert = open_alert(pool, id, "vm_stopped").await;
    assert!(alert.is_some(), "alert row still exists");
    assert!(alert.unwrap().1.is_some(), "alert is resolved when clear");
}

/// Rule 2: a running VM whose filesystem is over 90% raises `fs_full` once,
/// then resolves when usage drops.
#[tokio::test]
async fn fs_full_raises_once_and_resolves() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _project_id) = insert_vm_resource(pool, 10_002, "vm-fs").await;

    let fake = FakeMetrics::new();
    fake.set_vms(vec![vm_summary(10_002, "running")]);
    fake.set_filesystems(vec![AgentFilesystem {
        name: "root".into(),
        mountpoint: "/".into(),
        fs_type: "ext4".into(),
        total_bytes: Some(1000),
        used_bytes: Some(950), // 95% over the 90% threshold
    }]);

    let raised = check_once(pool, &fake).await.expect("first check");
    assert_eq!(raised, 1, "one fs_full alert is raised");
    assert_eq!(open_alert_count(pool, id, "fs_full").await, 1);

    // Still full: no duplicate.
    check_once(pool, &fake).await.expect("second check");
    assert_eq!(
        open_alert_count(pool, id, "fs_full").await,
        1,
        "no duplicate alert"
    );

    // Usage drops: the alert resolves.
    fake.set_filesystems(vec![AgentFilesystem {
        name: "root".into(),
        mountpoint: "/".into(),
        fs_type: "ext4".into(),
        total_bytes: Some(1000),
        used_bytes: Some(400), // 40% under the threshold
    }]);
    check_once(pool, &fake).await.expect("third check");
    let alert = open_alert(pool, id, "fs_full").await;
    assert!(alert.is_some(), "alert row still exists");
    assert!(alert.unwrap().1.is_some(), "alert is resolved when clear");
}

/// Rule 3: a running VM whose CPU stays over 95% for 15 minutes raises
/// `cpu_high` once, then resolves when CPU is no longer sustained that high.
#[tokio::test]
async fn cpu_high_raises_once_and_resolves() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _project_id) = insert_vm_resource(pool, 10_003, "vm-cpu").await;

    let fake = FakeMetrics::new();
    fake.set_vms(vec![vm_summary(10_003, "running")]);
    fake.set_filesystems(vec![AgentFilesystem {
        name: "root".into(),
        mountpoint: "/".into(),
        fs_type: "ext4".into(),
        total_bytes: Some(1000),
        used_bytes: Some(100),
    }]);
    fake.set_rrd_points(sustained_cpu_points(0.99, 15)); // sustained over 95%

    let raised = check_once(pool, &fake).await.expect("first check");
    assert_eq!(raised, 1, "one cpu_high alert is raised");
    assert_eq!(open_alert_count(pool, id, "cpu_high").await, 1);

    // Still sustained: no duplicate.
    check_once(pool, &fake).await.expect("second check");
    assert_eq!(
        open_alert_count(pool, id, "cpu_high").await,
        1,
        "no duplicate alert"
    );

    // CPU drops: the alert resolves.
    fake.set_rrd_points(sustained_cpu_points(0.5, 15));
    check_once(pool, &fake).await.expect("third check");
    let alert = open_alert(pool, id, "cpu_high").await;
    assert!(alert.is_some(), "alert row still exists");
    assert!(alert.unwrap().1.is_some(), "alert is resolved when clear");
}

/// Rule 4: a placed volume whose backing disk is missing raises
/// `storage_full` once, then resolves when the disk exists again.
#[tokio::test]
async fn storage_full_raises_once_and_resolves() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _project_id) = insert_placed_volume(pool).await;

    let fake = FakeMetrics::new();
    fake.set_volume_disk_exists(false); // disk missing

    let raised = check_once(pool, &fake).await.expect("first check");
    assert_eq!(raised, 1, "one storage_full alert is raised");
    assert_eq!(open_alert_count(pool, id, "storage_full").await, 1);

    // Still missing: no duplicate.
    check_once(pool, &fake).await.expect("second check");
    assert_eq!(
        open_alert_count(pool, id, "storage_full").await,
        1,
        "no duplicate alert"
    );

    // Disk exists again: the alert resolves.
    fake.set_volume_disk_exists(true);
    check_once(pool, &fake).await.expect("third check");
    let alert = open_alert(pool, id, "storage_full").await;
    assert!(alert.is_some(), "alert row still exists");
    assert!(alert.unwrap().1.is_some(), "alert is resolved when clear");
}

/// When nothing is wrong, no alert is raised and none is left open.
#[tokio::test]
async fn in_sync_means_no_alerts() {
    let Some((_test, db)) = test_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _project_id) = insert_vm_resource(pool, 10_004, "vm-ok").await;

    let fake = FakeMetrics::new();
    fake.set_vms(vec![vm_summary(10_004, "running")]);
    fake.set_filesystems(vec![AgentFilesystem {
        name: "root".into(),
        mountpoint: "/".into(),
        fs_type: "ext4".into(),
        total_bytes: Some(1000),
        used_bytes: Some(100),
    }]);
    fake.set_rrd_points(sustained_cpu_points(0.5, 15));

    let raised = check_once(pool, &fake).await.expect("check");
    assert_eq!(raised, 0, "no alert is raised when everything is fine");
    assert_eq!(open_alert_count(pool, id, "vm_stopped").await, 0);
    assert_eq!(open_alert_count(pool, id, "fs_full").await, 0);
    assert_eq!(open_alert_count(pool, id, "cpu_high").await, 0);
}

/// Inserts one placed volume (storage_id set, placement present) and returns
/// its `(id, project_id)`, with a placement whose disk the fake may report as
/// missing or present.
async fn insert_placed_volume(pool: &PgPool) -> (Uuid, Uuid) {
    let project: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test-project') returning id")
            .fetch_one(pool)
            .await
            .expect("insert project");
    let class: Uuid = sqlx::query_scalar(
        "insert into storage_classes (name) values ('test-storage') returning id",
    )
    .fetch_one(pool)
    .await
    .expect("insert storage class");
    let host: Uuid = sqlx::query_scalar("insert into hosts (name, pve_node, cpu_threads, memory_mib) values ('node-1', 'node-1', 4, 8192) returning id")
        .fetch_one(pool)
        .await
        .expect("insert host");
    let storage: Uuid = sqlx::query_scalar(
        "insert into host_storages (host_id, pve_storage, storage_class_id, total_bytes, used_bytes, observed_at)
         values ($1, 'local-lvm', $2, 107374182400, 0, now()) returning id",
    )
    .bind(host)
    .bind(class)
    .fetch_one(pool)
    .await
    .expect("insert host storage");
    let id: Uuid = sqlx::query_scalar(
        "insert into resources (project_id, kind, name) values ($1, 'volume', 'disk') returning id",
    )
    .bind(project)
    .fetch_one(pool)
    .await
    .expect("insert volume resource");
    sqlx::query("insert into volumes (id, size_gib, storage_class_id, storage_id, serial) values ($1, 10, $2, $3, 'nephos-vol-test')")
        .bind(id)
        .bind(class)
        .bind(storage)
        .execute(pool)
        .await
        .expect("insert volumes row");
    // The durable placement recorded by the volume provider (#663).
    let status = serde_json::json!({
        "placement": {
            "storage_id": storage,
            "node": "node-1",
            "storage": "local-lvm",
            "owner_vmid": 10_000,
            "volume_id": "local-lvm:vm-10000-disk-0"
        }
    });
    sqlx::query("update resources set status = $1 where id = $2")
        .bind(status)
        .bind(id)
        .execute(pool)
        .await
        .expect("record volume placement");
    let project_id: Uuid = sqlx::query_scalar("select project_id from resources where id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("read project_id");
    (id, project_id)
}
