//! Tests for the VM power and delete steps in `lifecycle.rs`.

use super::*;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
use nephos_core::operation::StepOutcome;
use nephos_core::provider::Outcome;
use nephos_store::{Database, TestDatabase};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use uuid::Uuid;

use fake_pve::{FakePve, Req};

pub(super) const TAG: &str = "nephos-managed";
pub(super) const NODE: &str = "node-1";
pub(super) const UPID: &str =
    "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmstart:10001:nephos@pve!panel:";
const DESTROY_UPID: &str =
    "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmdestroy:10001:nephos@pve!panel:";

fn active_tasks(f: &FakePve, vmid: u32, tasks: Value) -> &FakePve {
    f.on(
        "GET",
        &format!("/nodes/{NODE}/tasks?vmid={vmid}&source=active"),
        tasks,
    )
}

fn destroy_task_ok(f: &FakePve, vmid: u32) -> &FakePve {
    active_tasks(f, vmid, json!([]))
        .on(
            "DELETE",
            &format!("/nodes/{NODE}/qemu/{vmid}"),
            json!(DESTROY_UPID),
        )
        .on(
            "GET",
            &format!("/nodes/{NODE}/tasks/{DESTROY_UPID}/status"),
            json!({"status":"stopped","exitstatus":"OK"}),
        )
}

/// A test database, or `None` when no test Postgres is reachable.
pub(super) async fn test_db() -> Option<(TestDatabase, Database)> {
    let test = match TestDatabase::new().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("nephos-prov-vm: no test Postgres: {e}");
            return None;
        }
    };
    match Database::connect(test.url()).await {
        Ok(db) => Some((test, db)),
        Err(e) => {
            eprintln!("nephos-prov-vm: cannot migrate test database: {e}");
            None
        }
    }
}

pub(super) fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Seeds every table a `virtual_machines` row needs and returns `(id, vmid)`.
pub(super) async fn seed_vm(pool: &sqlx::PgPool) -> (Uuid, u32) {
    let project: (Uuid,) = sqlx::query_as("insert into projects (name) values ($1) returning id")
        .bind("test-project")
        .fetch_one(pool)
        .await
        .expect("insert project");

    sqlx::query("insert into resource_kinds (kind, service, display_name) values ('vm', 'compute', 'Virtual Machine') on conflict do nothing")
        .execute(pool)
        .await
        .expect("insert resource kind vm");
    sqlx::query("insert into resource_kinds (kind, service, display_name) values ('vpc', 'network', 'VPC') on conflict do nothing")
        .execute(pool)
        .await
        .expect("insert resource kind vpc");
    sqlx::query("insert into resource_kinds (kind, service, display_name) values ('subnet', 'network', 'Subnet') on conflict do nothing")
        .execute(pool)
        .await
        .expect("insert resource kind subnet");

    let vpc_id = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'vpc', 'vpc-1')",
    )
    .bind(vpc_id)
    .bind(project.0)
    .execute(pool)
    .await
    .expect("insert vpc resource");
    sqlx::query("insert into vpcs (id, kind, vrf_vni, sdn_zone) values ($1, 'vpc', 1, 'zone1')")
        .bind(vpc_id)
        .execute(pool)
        .await
        .expect("insert vpc");

    let subnet_id = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'subnet', 'subnet-1')",
    )
    .bind(subnet_id)
    .bind(project.0)
    .execute(pool)
    .await
    .expect("insert subnet resource");
    sqlx::query(
        "insert into subnets (id, kind, vpc_id, cidr, vni, vnet_id) values ($1, 'subnet', $2, '172.16.5.0/24', 101, 'nxsub1')",
    )
    .bind(subnet_id)
    .bind(vpc_id)
    .execute(pool)
    .await
    .expect("insert subnet");

    let host_id = Uuid::now_v7();
    sqlx::query(
        "insert into hosts (id, name, pve_node, cpu_threads, memory_mib) values ($1, 'node-1', 'node-1', 16, 32768)",
    )
    .bind(host_id)
    .execute(pool)
    .await
    .expect("insert host");

    let storage_class_id = Uuid::now_v7();
    sqlx::query("insert into storage_classes (id, name) values ($1, 'fast')")
        .bind(storage_class_id)
        .execute(pool)
        .await
        .expect("insert storage class");

    let storage_id = Uuid::now_v7();
    sqlx::query(
        "insert into host_storages (id, host_id, pve_storage, storage_class_id) values ($1, $2, 'local-lvm', $3)",
    )
    .bind(storage_id)
    .bind(host_id)
    .bind(storage_class_id)
    .execute(pool)
    .await
    .expect("insert host storage");

    let release_id = Uuid::now_v7();
    sqlx::query("insert into image_releases (id, distro, release, codename, display_name, offered) values ($1, 'ubuntu', '24.04', 'noble', 'Ubuntu 24.04', true)")
        .bind(release_id)
        .execute(pool)
        .await
        .expect("insert image release");

    sqlx::query(
        "insert into vmids (vmid, purpose) values (9001, 'template') on conflict do nothing",
    )
    .execute(pool)
    .await
    .expect("insert template vmid");

    let image_build_id = Uuid::now_v7();
    sqlx::query(
        "insert into image_builds (id, release_id, serial, reason, test_result, nas_volid, template_vmid) values ($1, $2, '1', 'manual', 'full', 'nas:import/u.qcow2', 9001)",
    )
    .bind(image_build_id)
    .bind(release_id)
    .execute(pool)
    .await
    .expect("insert image build");

    sqlx::query("insert into vmids (vmid, purpose) values (10001, 'vm') on conflict do nothing")
        .execute(pool)
        .await
        .expect("insert vmid");

    let id = Uuid::now_v7();
    let mac = crate::mac::MacAddress::from_uuid(id);
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'web-1')",
    )
    .bind(id)
    .bind(project.0)
    .execute(pool)
    .await
    .expect("insert vm resource");

    sqlx::query(
        "insert into virtual_machines (id, kind, vmid, subnet_id, host_id, image_build_id, boot_storage_class_id, boot_storage_id, vcpu, memory_mib, boot_disk_gib, cpu_type, mac_address, private_ip, login_user, power_state, desired_power, pve_task_upid) \
         values ($1, 'vm', 10001, $2, $3, $4, $5, $6, 2, 4096, 20, 'x86-64-v3', $7::macaddr, '172.16.5.2', 'ubuntu', 'stopped', 'running', null)",
    )
    .bind(id)
    .bind(subnet_id)
    .bind(host_id)
    .bind(image_build_id)
    .bind(storage_class_id)
    .bind(storage_id)
    .bind(mac.as_str())
    .execute(pool)
    .await
    .expect("insert virtual machine");

    (id, 10001)
}

pub(super) fn client_for(addr: SocketAddr) -> pve_client::PveClient {
    let mut cfg =
        pve_client::Config::new(&format!("http://{addr}"), "nephos@pve!panel", "secret").unwrap();
    cfg.task_poll_interval = Duration::from_millis(5);
    pve_client::PveClient::new(cfg).unwrap()
}

// ---- fake pve route helpers ------------------------------------------

pub(super) fn vm_config(f: &FakePve, vmid: u32) -> &FakePve {
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/config"),
        json!({"name": format!("vm-{vmid}"), "cores": 2, "tags": TAG}),
    )
    .on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/current"),
        json!({"status": "stopped", "qmpstatus": "stopped", "uptime": null}),
    )
}

pub(super) fn vm_status_running(f: &FakePve, vmid: u32) -> &FakePve {
    f.on(
        "GET",
        &format!("/nodes/{NODE}/qemu/{vmid}/status/current"),
        json!({"status": "running", "qmpstatus": "running", "uptime": 100u64}),
    )
}

pub(super) fn pool_member(f: &FakePve, vmid: u32) -> &FakePve {
    f.on("GET", "/pools/nephos", json!({"members": [{"id": format!("qemu/{vmid}"), "type": "qemu", "vmid": vmid, "node": NODE}]}))
}

pub(super) fn task_ok(f: &FakePve) -> &FakePve {
    // Any task status poll ends stopped/OK.
    f.on(
        "GET",
        &format!("/nodes/{NODE}/tasks/{UPID}/status"),
        json!({"status": "stopped", "exitstatus": "OK"}),
    )
}

/// A resource whose `desired_power` is `running` and whose row says stopped.
pub(super) fn stopped_resource(id: Uuid) -> Resource<VmSpec, VmStatus> {
    Resource::new(
        ResourceId::from_uuid(id),
        ProjectId::new(),
        Kind::Vm,
        "web-1",
        None,
        VmSpec {
            project_id: ProjectId::new(),
            image_build_id: Some(Uuid::now_v7()),
            subnet_id: Uuid::now_v7(),
            shape_id: None,
            vcpu: 2,
            memory_mib: 4096,
            boot_disk_gib: 20,
            boot_storage_class_id: Uuid::now_v7(),
            cpu_type: crate::spec::CpuType::X86_64_V3,
            cpu_limit: None,
            cpu_units: None,
            login_user: "ubuntu".into(),
            password_login: false,
            package_upgrade: true,
            serial_console: true,
            pinned_host_id: None,
            desired_power: DesiredPower::Running,
            backup_schedule: None,
            security_group_ids: Vec::new(),
        },
        VmStatus {
            vmid: 10001,
            host_id: Some(Uuid::now_v7()),
            boot_storage_id: Some(Uuid::now_v7()),
            mac_address: crate::mac::MacAddress::from_uuid(id).to_string(),
            private_ip: Some("172.16.5.2/32".into()),
            power_state: VmPowerState::Stopped,
            needs_restart: false,
            pve_task_upid: None,
            uptime: None,
        },
        None,
        now(),
    )
    .expect("valid resource")
}

mod create_net0;
mod create_resize;
mod delete;
mod fake_pve;
mod firewall;
mod rebuild;
mod rebuild_fake;
mod restart_sync;
mod restore;
mod start;
mod start_addons;
mod stop;
