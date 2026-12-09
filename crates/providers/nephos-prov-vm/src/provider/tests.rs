//! Unit tests for the VM provider's helpers.

use super::*;
use crate::CpuType;
use crate::spec::DesiredPower;
use nephos_core::condition::Condition;
use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
use nephos_store::{Database, TestDatabase};
use time::OffsetDateTime;

fn at(s: &str) -> OffsetDateTime {
    let format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]Z");
    let defaults = time::parsing::Parsed::new()
        .with_offset_hour(0)
        .expect("offset hour")
        .with_offset_minute_signed(0)
        .expect("offset minute");
    OffsetDateTime::parse_with_defaults(s.as_bytes(), &format, defaults).expect("time")
}

fn spec() -> VmSpec {
    VmSpec {
        project_id: ProjectId::new(),
        image_build_id: Uuid::now_v7(),
        subnet_id: Uuid::now_v7(),
        shape_id: None,
        vcpu: 2,
        memory_mib: 2048,
        boot_disk_gib: 20,
        boot_storage_class_id: Uuid::now_v7(),
        cpu_type: CpuType::X86_64_V3,
        cpu_limit: None,
        cpu_units: None,
        login_user: "ciuser".to_owned(),
        password_login: false,
        package_upgrade: false,
        serial_console: false,
        pinned_host_id: None,
        desired_power: DesiredPower::Running,
    }
}

fn status() -> VmStatus {
    VmStatus {
        vmid: 100,
        host_id: None,
        boot_storage_id: None,
        mac_address: "00:11:22:33:44:55".to_owned(),
        private_ip: None,
        power_state: VmPowerState::Provisioning,
        needs_restart: false,
        pve_task_upid: None,
        uptime: None,
    }
}

fn resource(status: VmStatus) -> Resource<VmSpec, VmStatus> {
    Resource::new(
        ResourceId::new(),
        ProjectId::new(),
        Kind::Vm,
        "vm-1",
        None,
        spec(),
        status,
        None,
        at("2026-12-06T08:00:00Z"),
    )
    .expect("valid resource")
}

#[test]
fn started_at_is_none_without_a_booted_condition() {
    let r = resource(status());
    assert_eq!(started_at(&r), None);
}

#[test]
fn started_at_parses_the_started_stamp() {
    let started = at("2026-12-06T08:00:00Z");
    let mut r = resource(status());
    r.set_condition(
        Condition::new(ConditionType::Booted, ConditionStatus::True, 1, started)
            .with_reason(format!("started={}", rfc3339(started))),
    );
    assert_eq!(started_at(&r), Some(started));
}

#[test]
fn agent_deadline_passed_is_false_without_a_stamp() {
    // The bug: a crash before the step commit left no `started=` stamp, so
    // the guest never times out.
    let r = resource(status());
    let now = at("2026-12-06T08:10:00Z");
    assert!(!agent_deadline_passed(&r, now, Duration::from_secs(60)));
}

#[test]
fn agent_deadline_passed_after_the_timeout() {
    let started = at("2026-12-06T08:00:00Z");
    let mut r = resource(status());
    r.set_condition(
        Condition::new(ConditionType::Booted, ConditionStatus::True, 1, started)
            .with_reason(format!("started={}", rfc3339(started))),
    );
    let now = at("2026-12-06T08:02:00Z");
    assert!(agent_deadline_passed(&r, now, Duration::from_secs(60)));
}

#[test]
fn agent_deadline_passed_before_the_timeout() {
    let started = at("2026-12-06T08:00:00Z");
    let mut r = resource(status());
    r.set_condition(
        Condition::new(ConditionType::Booted, ConditionStatus::True, 1, started)
            .with_reason(format!("started={}", rfc3339(started))),
    );
    let now = at("2026-12-06T08:00:30Z");
    assert!(!agent_deadline_passed(&r, now, Duration::from_secs(60)));
}

// ---- gateway host config bumps (AD-06) ---------------------------------
//
// The address is the gateway host's dnsmasq reservation: the create path
// (`step_place`, and the re-reserve retry in `reconcile_inner`) and the
// failure cleanup (`rollback`) bump the host running the subnet's VPC
// gateway when — and only when — the address changes. These tests drive
// the real call sites against the test database.

/// A test database, or `None` when no test Postgres is reachable.
async fn bump_db() -> Option<(TestDatabase, Database)> {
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

/// Seeds a project, VPC, subnet, host, storage and a VM row with no
/// placement and no address. Returns `(vm id, subnet id, host id)`.
async fn seed_unplaced_vm(pool: &sqlx::PgPool) -> (Uuid, Uuid, Uuid) {
    let project: (Uuid,) = sqlx::query_as("insert into projects (name) values ($1) returning id")
        .bind("test-project")
        .fetch_one(pool)
        .await
        .expect("insert project");
    sqlx::query(
        "insert into resource_kinds (kind, service, display_name) values ('vm', 'compute', 'Virtual Machine') on conflict do nothing",
    )
    .execute(pool)
    .await
    .expect("insert resource kind vm");
    sqlx::query(
        "insert into resource_kinds (kind, service, display_name) values ('vpc', 'network', 'VPC') on conflict do nothing",
    )
    .execute(pool)
    .await
    .expect("insert resource kind vpc");
    sqlx::query(
        "insert into resource_kinds (kind, service, display_name) values ('subnet', 'network', 'Subnet') on conflict do nothing",
    )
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
        "insert into host_storages (id, host_id, pve_storage, storage_class_id, total_bytes, used_bytes) values ($1, $2, 'local-lvm', $3, 1099511627776, 0)",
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
        "insert into vmids (vmid, purpose) values (9001, 'template'), (10001, 'vm') on conflict do nothing",
    )
    .execute(pool)
    .await
    .expect("insert vmids");
    let image_build_id = Uuid::now_v7();
    sqlx::query(
        "insert into image_builds (id, release_id, serial, reason, test_result, nas_volid, template_vmid) values ($1, $2, '1', 'manual', 'full', 'nas:import/u.qcow2', 9001)",
    )
    .bind(image_build_id)
    .bind(release_id)
    .execute(pool)
    .await
    .expect("insert image build");

    let id = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', 'web-1')",
    )
    .bind(id)
    .bind(project.0)
    .execute(pool)
    .await
    .expect("insert vm resource");
    let mac = crate::mac::MacAddress::from_uuid(id);
    sqlx::query(
        "insert into virtual_machines (id, kind, vmid, subnet_id, image_build_id, boot_storage_class_id, vcpu, memory_mib, boot_disk_gib, cpu_type, mac_address, login_user, power_state, desired_power, pve_task_upid) \
         values ($1, 'vm', 10001, $2, $3, $4, 2, 4096, 20, 'x86-64-v3', $5::macaddr, 'ubuntu', 'stopped', 'running', null)",
    )
    .bind(id)
    .bind(subnet_id)
    .bind(image_build_id)
    .bind(storage_class_id)
    .bind(mac.as_str())
    .execute(pool)
    .await
    .expect("insert virtual machine");

    (id, subnet_id, host_id)
}

/// Places the seeded subnet's VPC gateway on the seeded host.
async fn place_gateway(pool: &sqlx::PgPool, subnet_id: Uuid, host_id: Uuid) {
    let vpc_id: Uuid = sqlx::query_scalar("select vpc_id from subnets where id = $1")
        .bind(subnet_id)
        .fetch_one(pool)
        .await
        .expect("read vpc_id");
    // The gateway is a child resource of the VPC (vpc_gateways.id, kind
    // reference a resources row).
    let gateway_id = Uuid::now_v7();
    sqlx::query(
        "insert into resources (id, project_id, kind, name, parent_id) \
         values ($1, (select project_id from resources where id = $2), 'gateway', 'gw-1', $2)",
    )
    .bind(gateway_id)
    .bind(vpc_id)
    .execute(pool)
    .await
    .expect("insert gateway resource");
    sqlx::query("insert into vpc_gateways (id, vpc_id, host_id) values ($1, $2, $3)")
        .bind(gateway_id)
        .bind(vpc_id)
        .bind(host_id)
        .execute(pool)
        .await
        .expect("insert vpc_gateway");
}

/// The gateway host's current config version.
async fn config_version(pool: &sqlx::PgPool, host_id: Uuid) -> i64 {
    sqlx::query_scalar("select config_version from hosts where id = $1")
        .bind(host_id)
        .fetch_one(pool)
        .await
        .expect("read config_version")
}

/// A context whose Proxmox client is never called (no clone happens here).
fn bump_ctx(pool: &sqlx::PgPool) -> VmCtx {
    let cfg = pve_client::Config::new("http://127.0.0.1:9", "nephos@pve!panel", "secret")
        .expect("pve config");
    VmCtx::new(
        pool.clone(),
        pve_client::PveClient::new(cfg).expect("pve client"),
    )
}

fn vm_resource(id: Uuid, row: &crate::row::VmRow) -> Resource<VmSpec, VmStatus> {
    Resource::new(
        ResourceId::from_uuid(id),
        ProjectId::new(),
        Kind::Vm,
        "web-1",
        None,
        row.spec.clone(),
        row.status.clone(),
        None,
        OffsetDateTime::now_utc(),
    )
    .expect("valid resource")
}

#[tokio::test]
async fn first_address_bumps_the_gateway_host() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, subnet_id, host_id) = seed_unplaced_vm(pool).await;
    place_gateway(pool, subnet_id, host_id).await;
    let ctx = bump_ctx(pool);
    let mut row = crate::row::load(pool, id)
        .await
        .expect("load row")
        .expect("row");
    let mut r = vm_resource(id, &row);

    VmProvider
        .step_place(&ctx, &mut r, &mut row, OffsetDateTime::now_utc())
        .await
        .expect("step_place");

    assert!(row.status.private_ip.is_some(), "the address was allocated");
    assert_eq!(
        config_version(pool, host_id).await,
        1,
        "the gateway host's config version bumped"
    );
}

#[tokio::test]
async fn retry_with_the_same_address_does_not_bump() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, subnet_id, host_id) = seed_unplaced_vm(pool).await;
    place_gateway(pool, subnet_id, host_id).await;
    // A crash between the allocation and the status write left the address
    // on the row: a retry re-allocates and gets the same address back.
    sqlx::query("update virtual_machines set private_ip = '172.16.5.7' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("set address");
    let ctx = bump_ctx(pool);
    let mut row = crate::row::load(pool, id)
        .await
        .expect("load row")
        .expect("row");
    let mut r = vm_resource(id, &row);

    VmProvider
        .step_place(&ctx, &mut r, &mut row, OffsetDateTime::now_utc())
        .await
        .expect("step_place");

    assert_eq!(
        row.status.private_ip.as_deref(),
        Some("172.16.5.7"),
        "the held address was kept"
    );
    assert_eq!(
        config_version(pool, host_id).await,
        0,
        "an unchanged address does not bump"
    );
}

#[tokio::test]
async fn release_bumps_the_gateway_host() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, subnet_id, host_id) = seed_unplaced_vm(pool).await;
    place_gateway(pool, subnet_id, host_id).await;
    sqlx::query("update virtual_machines set private_ip = '172.16.5.7' where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .expect("set address");
    let ctx = bump_ctx(pool);
    let row = crate::row::load(pool, id)
        .await
        .expect("load row")
        .expect("row");
    let mut r = vm_resource(id, &row);
    // The clone completed, so the rollback keeps the VM and only frees the
    // address (no Proxmox call happens).
    r.set_condition(Condition::new(
        ConditionType::Cloned,
        ConditionStatus::True,
        1,
        OffsetDateTime::now_utc(),
    ));

    VmProvider.rollback(&ctx, &r).await.expect("rollback");

    let held: bool =
        sqlx::query_scalar("select private_ip is not null from virtual_machines where id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("read private_ip");
    assert!(!held, "the address was released");
    assert_eq!(
        config_version(pool, host_id).await,
        1,
        "the gateway host's config version bumped"
    );
}
