//! Device step: an attached device pins the VM to the host it lives on
//! (DEV-01/02).

use super::*;
use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
use nephos_store::{Database, TestDatabase};
use uuid::Uuid;

async fn harness() -> Option<(TestDatabase, Database)> {
    let test = TestDatabase::new().await.ok()?;
    let db = Database::connect(test.url()).await.ok()?;
    Some((test, db))
}

/// Inserts a project, a host, a VM on `vm_host`, and a device attached to the
/// VM that lives on `device_host`. Returns the VM id, the VM's host and the
/// device's host.
async fn fixture(pool: &sqlx::PgPool, vm_host: Uuid, device_host: Uuid) -> (Uuid, Uuid) {
    let project: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let vpc = Uuid::now_v7();
    let subnet = Uuid::now_v7();
    let storage = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name, phase) values ($1, $2, 'vpc', 'vpc-1', 'ready'), ($3, $2, 'subnet', 'subnet-1', 'ready')")
        .bind(vpc).bind(project).bind(subnet).execute(pool).await.unwrap();
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 1, 'zone1')")
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, '10.10.40.0/24', 101, 'vnet1')")
        .bind(subnet).bind(vpc).execute(pool).await.unwrap();
    sqlx::query("insert into storage_classes (id, name) values ($1, 'fast')")
        .bind(storage)
        .execute(pool)
        .await
        .unwrap();
    let vm_id = Uuid::now_v7();
    let device_id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name, phase) values ($1, $2, 'vm', 'vm-1', 'pending')")
        .bind(vm_id).bind(project).execute(pool).await.unwrap();
    // hosts.name is unique: give each inserted host a distinct name.
    sqlx::query("insert into hosts (id, name, pve_node, cpu_threads, memory_mib) values ($1, 'node-1', 'node-1', 8, 32768)")
        .bind(vm_host).execute(pool).await.unwrap();
    if device_host != vm_host {
        sqlx::query("insert into hosts (id, name, pve_node, cpu_threads, memory_mib) values ($1, 'node-2', 'node-2', 8, 32768)")
            .bind(device_host).execute(pool).await.unwrap();
    }
    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines (id, kind, vmid, subnet_id, vcpu, memory_mib, boot_disk_gib, \
                    boot_storage_class_id, mac_address, login_user, desired_power, host_id) \
                 values ($1, 'vm', 10001, $2, 2, 2048, 20, $3, '02:00:00:00:00:0a', 'ciuser', 'stopped', $4)",
    )
    .bind(vm_id)
    .bind(subnet)
    .bind(storage)
    .bind(Some(vm_host))   // host_id
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "insert into devices (id, host_id, pve_mapping, kind, name, vm_id) \
                 values ($1, $2, 'pci_0000:06:00.0', 'pci', 'gpu', $3)",
    )
    .bind(device_id)
    .bind(device_host)
    .bind(vm_id)
    .execute(pool)
    .await
    .unwrap();
    (vm_id, device_host)
}

#[tokio::test]
async fn device_pins_vm_to_its_host() {
    let Some((test, db)) = harness().await else {
        return;
    };
    let pool = db.pool();
    let host = Uuid::now_v7();
    let (vm_id, device_host) = fixture(pool, host, host).await;
    assert_eq!(host, device_host);
    let ctx = VmCtx::new(
        pool.clone(),
        pve_client::PveClient::new(
            pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!panel", "secret").unwrap(),
        )
        .unwrap(),
    );
    let r = Resource::new(
        ResourceId::from_uuid(vm_id),
        ProjectId::new(),
        Kind::Vm,
        "vm-1",
        None,
        VmSpec {
            project_id: ProjectId::new(),
            image_build_id: Some(Uuid::now_v7()),
            subnet_id: Uuid::now_v7(),
            shape_id: None,
            vcpu: 2,
            memory_mib: 2048,
            boot_disk_gib: 20,
            boot_storage_class_id: Uuid::now_v7(),
            cpu_type: crate::spec::CpuType::X86_64_V3,
            cpu_limit: None,
            cpu_units: None,
            login_user: "ciuser".to_owned(),
            password_login: false,
            package_upgrade: false,
            serial_console: false,
            pinned_host_id: None,
            desired_power: crate::spec::DesiredPower::Stopped,
            backup_schedule: None,
            security_group_ids: Vec::new(),
        },
        VmStatus {
            vmid: 10_001,
            host_id: Some(host),
            boot_storage_id: None,
            mac_address: "02:00:00:00:00:0a".to_owned(),
            private_ip: None,
            power_state: VmPowerState::Stopped,
            needs_restart: false,
            pve_task_upid: None,
            uptime: None,
        },
        None,
        time::OffsetDateTime::now_utc(),
    )
    .expect("valid resource");
    let row = VmRow {
        restore_snapshot_id: None,
        rebuild: Default::default(),
        id: vm_id,
        name: "vm-1".to_owned(),
        spec: r.spec.clone(),
        status: VmStatus {
            host_id: Some(host),
            ..r.status.clone()
        },
    };
    let outcome = VmProvider.step_device(&ctx, &r, &row).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Progress(step)
            if step.name == "device" && step.outcome == StepOutcome::Ok
    ));
    drop(test);
}

#[tokio::test]
async fn device_on_other_host_is_refused() {
    let Some((test, db)) = harness().await else {
        return;
    };
    let pool = db.pool();
    let vm_host = Uuid::now_v7();
    let device_host = Uuid::now_v7();
    let (vm_id, _) = fixture(pool, vm_host, device_host).await;
    let ctx = VmCtx::new(
        pool.clone(),
        pve_client::PveClient::new(
            pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!panel", "secret").unwrap(),
        )
        .unwrap(),
    );
    let r = Resource::new(
        ResourceId::from_uuid(vm_id),
        ProjectId::new(),
        Kind::Vm,
        "vm-1",
        None,
        VmSpec {
            project_id: ProjectId::new(),
            image_build_id: Some(Uuid::now_v7()),
            subnet_id: Uuid::now_v7(),
            shape_id: None,
            vcpu: 2,
            memory_mib: 2048,
            boot_disk_gib: 20,
            boot_storage_class_id: Uuid::now_v7(),
            cpu_type: crate::spec::CpuType::X86_64_V3,
            cpu_limit: None,
            cpu_units: None,
            login_user: "ciuser".to_owned(),
            password_login: false,
            package_upgrade: false,
            serial_console: false,
            pinned_host_id: None,
            desired_power: crate::spec::DesiredPower::Stopped,
            backup_schedule: None,
            security_group_ids: Vec::new(),
        },
        VmStatus {
            vmid: 10_001,
            host_id: Some(vm_host),
            boot_storage_id: None,
            mac_address: "02:00:00:00:00:0a".to_owned(),
            private_ip: None,
            power_state: VmPowerState::Stopped,
            needs_restart: false,
            pve_task_upid: None,
            uptime: None,
        },
        None,
        time::OffsetDateTime::now_utc(),
    )
    .expect("valid resource");
    let row = VmRow {
        restore_snapshot_id: None,
        rebuild: Default::default(),
        id: vm_id,
        name: "vm-1".to_owned(),
        spec: r.spec.clone(),
        status: VmStatus {
            host_id: Some(vm_host),
            ..r.status.clone()
        },
    };
    let err = VmProvider.step_device(&ctx, &r, &row).await.unwrap_err();
    assert!(matches!(err, Error::DevicePinsHost { .. }), "{err:?}");
    drop(test);
}

#[tokio::test]
async fn no_attached_device_is_skipped() {
    let Some((test, db)) = harness().await else {
        return;
    };
    let pool = db.pool();
    let host = Uuid::now_v7();
    let project: Uuid =
        sqlx::query_scalar("insert into projects (name) values ('test') returning id")
            .fetch_one(pool)
            .await
            .unwrap();
    let vpc = Uuid::now_v7();
    let subnet = Uuid::now_v7();
    let storage = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name, phase) values ($1, $2, 'vpc', 'vpc-1', 'ready'), ($3, $2, 'subnet', 'subnet-1', 'ready')")
        .bind(vpc).bind(project).bind(subnet).execute(pool).await.unwrap();
    sqlx::query("insert into vpcs (id, vrf_vni, sdn_zone) values ($1, 1, 'zone1')")
        .bind(vpc)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("insert into subnets (id, vpc_id, cidr, vni, vnet_id) values ($1, $2, '10.10.40.0/24', 101, 'vnet1')")
        .bind(subnet).bind(vpc).execute(pool).await.unwrap();
    sqlx::query("insert into storage_classes (id, name) values ($1, 'fast')")
        .bind(storage)
        .execute(pool)
        .await
        .unwrap();
    let vm_id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name, phase) values ($1, $2, 'vm', 'vm-1', 'pending')")
        .bind(vm_id).bind(project).execute(pool).await.unwrap();
    sqlx::query("insert into hosts (id, name, pve_node, cpu_threads, memory_mib) values ($1, 'node-1', 'node-1', 8, 32768)")
        .bind(host).execute(pool).await.unwrap();
    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "insert into virtual_machines (id, kind, vmid, subnet_id, vcpu, memory_mib, boot_disk_gib, \
                    boot_storage_class_id, mac_address, login_user, desired_power, host_id) \
                 values ($1, 'vm', 10001, $2, 2, 2048, 20, $3, '02:00:00:00:00:0a', 'ciuser', 'stopped', $4)",
    )
    .bind(vm_id)
    .bind(subnet)
    .bind(storage)
    .bind(Some(host))
    .execute(pool)
    .await
    .unwrap();
    let ctx = VmCtx::new(
        pool.clone(),
        pve_client::PveClient::new(
            pve_client::Config::new("http://127.0.0.1:1", "nephos@pve!panel", "secret").unwrap(),
        )
        .unwrap(),
    );
    let r = Resource::new(
        ResourceId::from_uuid(vm_id),
        ProjectId::new(),
        Kind::Vm,
        "vm-1",
        None,
        VmSpec {
            project_id: ProjectId::new(),
            image_build_id: Some(Uuid::now_v7()),
            subnet_id: Uuid::now_v7(),
            shape_id: None,
            vcpu: 2,
            memory_mib: 2048,
            boot_disk_gib: 20,
            boot_storage_class_id: Uuid::now_v7(),
            cpu_type: crate::spec::CpuType::X86_64_V3,
            cpu_limit: None,
            cpu_units: None,
            login_user: "ciuser".to_owned(),
            password_login: false,
            package_upgrade: false,
            serial_console: false,
            pinned_host_id: None,
            desired_power: crate::spec::DesiredPower::Stopped,
            backup_schedule: None,
            security_group_ids: Vec::new(),
        },
        VmStatus {
            vmid: 10_001,
            host_id: Some(host),
            boot_storage_id: None,
            mac_address: "02:00:00:00:00:0a".to_owned(),
            private_ip: None,
            power_state: VmPowerState::Stopped,
            needs_restart: false,
            pve_task_upid: None,
            uptime: None,
        },
        None,
        time::OffsetDateTime::now_utc(),
    )
    .expect("valid resource");
    let row = VmRow {
        restore_snapshot_id: None,
        rebuild: Default::default(),
        id: vm_id,
        name: "vm-1".to_owned(),
        spec: r.spec.clone(),
        status: VmStatus {
            host_id: Some(host),
            ..r.status.clone()
        },
    };
    let outcome = VmProvider.step_device(&ctx, &r, &row).await.unwrap();
    assert!(matches!(
        outcome,
        Outcome::Progress(step)
            if step.name == "device" && step.outcome == StepOutcome::Skipped
    ));
    drop(test);
}
