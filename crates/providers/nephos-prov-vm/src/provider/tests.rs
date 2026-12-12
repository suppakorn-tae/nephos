//! Unit tests for the VM provider's helpers.

use super::*;
use crate::{CpuType, spec::DesiredPower};
use nephos_core::condition::Condition;
use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
use nephos_sched::{ClusterLimits, Placement, PlacementError, Reason, Thresholds};
use nephos_store::{DEFAULT_VM_MEMORY_OVERHEAD_MIB, Database, TestDatabase, hosts};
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
        image_build_id: Some(Uuid::now_v7()),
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
        backup_schedule: None,
        security_group_ids: Vec::new(),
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
    sqlx::query("insert into vmids (vmid, purpose) values (9001, 'template')")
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

    let id = insert_unplaced_vm(
        pool,
        project.0,
        subnet_id,
        Some(image_build_id),
        storage_class_id,
        "web-1",
        10001,
    )
    .await;
    (id, subnet_id, host_id)
}

async fn insert_unplaced_vm(
    pool: &sqlx::PgPool,
    project_id: Uuid,
    subnet_id: Uuid,
    image_build_id: Option<Uuid>,
    storage_class_id: Uuid,
    name: &str,
    vmid: i32,
) -> Uuid {
    sqlx::query("insert into vmids (vmid, purpose) values ($1, 'vm')")
        .bind(vmid)
        .execute(pool)
        .await
        .expect("insert vmid");
    let id = Uuid::now_v7();
    sqlx::query("insert into resources (id, project_id, kind, name) values ($1, $2, 'vm', $3)")
        .bind(id)
        .bind(project_id)
        .bind(name)
        .execute(pool)
        .await
        .expect("insert vm resource");
    let mac = crate::mac::MacAddress::from_uuid(id);
    sqlx::query(
        "insert into virtual_machines (id, kind, vmid, subnet_id, image_build_id, boot_storage_class_id, vcpu, memory_mib, boot_disk_gib, cpu_type, mac_address, login_user, power_state, desired_power, pve_task_upid) \
         values ($1, 'vm', $2, $3, $4, $5, 2, 4096, 20, 'x86-64-v3', $6::macaddr, 'ubuntu', 'stopped', 'running', null)",
    )
    .bind(id)
    .bind(vmid)
    .bind(subnet_id)
    .bind(image_build_id)
    .bind(storage_class_id)
    .bind(mac.as_str())
    .execute(pool)
    .await
    .expect("insert virtual machine");

    id
}

#[tokio::test]
async fn load_adopted_vm_without_an_image_build() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, _) = seed_unplaced_vm(pool).await;
    sqlx::query("update virtual_machines set image_build_id = null where id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    let row = row::load(pool, id).await.unwrap().unwrap();
    assert_eq!(row.spec.image_build_id, None);
}

/// Places the seeded subnet's VPC gateway on the seeded host.
async fn place_gateway(pool: &sqlx::PgPool, subnet_id: Uuid, host_id: Uuid) {
    let mut tx = pool.begin().await.unwrap();
    insert_gateway(&mut tx, subnet_id, host_id).await;
    tx.commit().await.unwrap();
}

async fn insert_gateway(conn: &mut sqlx::PgConnection, subnet_id: Uuid, host_id: Uuid) {
    let vpc_id: Uuid = sqlx::query_scalar("select vpc_id from subnets where id = $1")
        .bind(subnet_id)
        .fetch_one(&mut *conn)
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
    .execute(&mut *conn)
    .await
    .expect("insert gateway resource");
    sqlx::query("insert into vpc_gateways (id, vpc_id, host_id) values ($1, $2, $3)")
        .bind(gateway_id)
        .bind(vpc_id)
        .bind(host_id)
        .execute(conn)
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
    // Replaying placement must preserve an address that's already committed.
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
async fn interrupted_gateway_bump_rolls_back_the_address() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, subnet_id, host_id) = seed_unplaced_vm(pool).await;
    place_gateway(pool, subnet_id, host_id).await;
    let ctx = bump_ctx(pool);
    let vm = row::load(pool, id).await.unwrap().unwrap();
    let mut r = vm_resource(id, &vm);
    // Interrupt the bump only after observing the reservation in its transaction.
    sqlx::raw_sql(
        "create function interrupt_bump() returns trigger language plpgsql as $$
         begin
           if exists (select 1 from virtual_machines where private_ip is not null) then
             raise sqlstate '57014' using message = 'interrupted after reservation';
           end if;
           raise exception 'reservation missing at bump';
         end
         $$;
         create trigger interrupt_bump before update of config_version on hosts
         for each row execute function interrupt_bump();",
    )
    .execute(pool)
    .await
    .unwrap();

    // First interrupt placement, then interrupt re-reservation on the placed VM.
    for _ in 0..2 {
        let error = VmProvider
            .reconcile_inner(&ctx, &mut r)
            .await
            .expect_err("interrupt the bump");
        let persisted = row::load(pool, id).await.unwrap().unwrap();
        assert_eq!(persisted.status.host_id, Some(host_id));
        assert_eq!(config_version(pool, host_id).await, 0);
        assert!(persisted.status.private_ip.is_none());
        assert!(error.to_string().contains("interrupted after reservation"));
    }

    sqlx::query("drop trigger interrupt_bump on hosts")
        .execute(pool)
        .await
        .unwrap();
    // The placed VM re-reserves before contacting the unavailable test PVE.
    for _ in 0..2 {
        assert!(matches!(
            VmProvider.reconcile_inner(&ctx, &mut r).await,
            Err(Error::Pve(pve_client::Error::Transport(_)))
        ));
        let ip: String =
            sqlx::query_scalar("select host(private_ip) from virtual_machines where id = $1")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(ip, "172.16.5.3");
        assert_eq!(config_version(pool, host_id).await, 1);
    }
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

async fn choose_placement(pool: &sqlx::PgPool, vm: &VmRow) -> Placement {
    let request = vm.spec.placement_request().unwrap();
    let candidates = hosts::candidates(pool, DEFAULT_VM_MEMORY_OVERHEAD_MIB)
        .await
        .unwrap();
    let limits = ClusterLimits::default();
    nephos_sched::place(&candidates, &request, Thresholds::default(), limits).unwrap()
}
async fn record_placement(pool: &sqlx::PgPool, id: Uuid, placement: &Placement) -> row::Placed {
    let mut vm = row::load(pool, id).await.unwrap().unwrap();
    row::set_placement(
        pool,
        &mut vm,
        placement,
        DEFAULT_VM_MEMORY_OVERHEAD_MIB,
        &crate::mac::MacAddress::from_uuid(id),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn placement_rechecks_maintenance_under_the_host_lock() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let vm = row::load(pool, id).await.unwrap().unwrap();
    let placement = choose_placement(pool, &vm).await;
    assert_eq!(placement.host_id, host_id);

    assert!(hosts::set_maintenance(pool, host_id, true).await.unwrap());

    assert_eq!(
        record_placement(pool, id, &placement).await,
        row::Placed::HostNoLongerFits(PlacementError::NoCapacity(vec![(
            host_id,
            Reason::Maintenance,
        )]))
    );
    assert_eq!(
        row::load(pool, id).await.unwrap().unwrap().status,
        vm.status
    );
}

#[tokio::test]
async fn placement_rechecks_capacity_under_the_host_lock() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let vm = row::load(pool, id).await.unwrap().unwrap();
    let placement = choose_placement(pool, &vm).await;
    assert_eq!(placement.host_id, host_id);
    let below_need = i32::try_from(vm.spec.memory_mib).unwrap() - 1;

    assert!(
        hosts::set_memory_limit_mib(pool, host_id, Some(below_need))
            .await
            .unwrap()
    );

    assert_eq!(
        record_placement(pool, id, &placement).await,
        row::Placed::HostNoLongerFits(PlacementError::NoCapacity(vec![(
            host_id,
            Reason::Memory {
                requested_mib: i64::from(below_need) + 1,
                free_mib: i64::from(below_need),
            },
        )]))
    );
    assert_eq!(
        row::load(pool, id).await.unwrap().unwrap().status,
        vm.status
    );
}

/// Wait until the workers are blocked by the test's database locks.
async fn wait_for_lock_waiters(pool: &sqlx::PgPool, expected: i64, blocker: Option<i32>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let count: i64 = sqlx::query_scalar(
                "select count(*) from pg_stat_activity \
                 where datname = current_database() and wait_event_type = 'Lock' \
                 and ($1::integer is null or $1 = any(pg_blocking_pids(pid)))",
            )
            .bind(blocker)
            .fetch_one(pool)
            .await
            .unwrap();
            if count >= expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("worker reached the database lock");
}

async fn seed_fallback(pool: &sqlx::PgPool, storage_class: Uuid) -> (Uuid, Uuid) {
    let fallback = hosts::upsert_host(
        pool,
        &hosts::HostInventory {
            pve_node: "node-2".to_owned(),
            cpu_threads: 32,
            memory_mib: 16384,
        },
    )
    .await
    .unwrap();
    let storage = hosts::upsert_storage(
        pool,
        fallback,
        &hosts::StorageInventory {
            pve_storage: "local-lvm".to_owned(),
            total_bytes: 100 * GIB,
            used_bytes: 0,
        },
        OffsetDateTime::now_utc(),
    )
    .await
    .unwrap();
    hosts::set_storage_class(pool, storage, Some(storage_class))
        .await
        .unwrap();
    (fallback, storage)
}

#[tokio::test]
async fn placement_retries_with_a_fresh_candidate_after_the_host_changes() {
    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (id, _, host_id) = seed_unplaced_vm(pool).await;
    let mut vm = row::load(pool, id).await.unwrap().unwrap();
    let (fallback, storage) = seed_fallback(pool, vm.spec.boot_storage_class_id).await;
    assert_eq!(choose_placement(pool, &vm).await.host_id, host_id);

    let mut tx = pool.begin().await.unwrap();
    hosts::set_maintenance(&mut *tx, host_id, true)
        .await
        .unwrap();
    let ctx = bump_ctx(pool);
    let mut r = vm_resource(id, &vm);
    let (outcome, ()) = tokio::join!(
        VmProvider.step_place(&ctx, &mut r, &mut vm, OffsetDateTime::now_utc()),
        async {
            wait_for_lock_waiters(pool, 1, None).await;
            tx.commit().await.unwrap();
        },
    );
    outcome.unwrap();
    assert_eq!(r.status.host_id, Some(fallback));
    assert_eq!(r.status.boot_storage_id, Some(storage));
    let persisted = row::load(pool, id).await.unwrap().unwrap().status;
    assert_eq!(persisted.host_id, Some(fallback));
    assert_eq!(persisted.boot_storage_id, Some(storage));
}

#[tokio::test]
async fn concurrent_placements_can_only_record_one_vm_when_one_fits() {
    use row::Placed::{AlreadyPlaced, HostNoLongerFits, Recorded};

    let Some((_test, db)) = bump_db().await else {
        return;
    };
    let pool = db.pool();
    let (first_id, subnet_id, host_id) = seed_unplaced_vm(pool).await;
    let first = row::load(pool, first_id).await.unwrap().unwrap();
    let second_id = insert_unplaced_vm(
        pool,
        first.spec.project_id.as_uuid(),
        subnet_id,
        first.spec.image_build_id,
        first.spec.boot_storage_class_id,
        "web-2",
        10002,
    )
    .await;
    let limit = i32::try_from(first.spec.memory_mib).unwrap();
    hosts::set_memory_limit_mib(pool, host_id, Some(limit))
        .await
        .unwrap();
    let placement = choose_placement(pool, &first).await;

    let mut tx = pool.begin().await.unwrap();
    hosts::lock_candidate(&mut tx, host_id, DEFAULT_VM_MEMORY_OVERHEAD_MIB)
        .await
        .unwrap();
    let (first_result, second_result, ()) = tokio::join!(
        record_placement(pool, first_id, &placement),
        record_placement(pool, second_id, &placement),
        async {
            wait_for_lock_waiters(pool, 2, None).await;
            tx.commit().await.unwrap();
        },
    );
    let (winner, loser) = match (first_result, second_result) {
        (Recorded, HostNoLongerFits(_)) => (first_id, second_id),
        (HostNoLongerFits(_), Recorded) => (second_id, first_id),
        results => panic!("expected one recorded placement, got {results:?}"),
    };
    assert_eq!(
        row::load(pool, winner)
            .await
            .unwrap()
            .unwrap()
            .status
            .host_id,
        Some(host_id)
    );
    assert_eq!(
        row::load(pool, loser)
            .await
            .unwrap()
            .unwrap()
            .status
            .host_id,
        None
    );
    assert_eq!(
        record_placement(pool, winner, &placement).await,
        AlreadyPlaced
    );
}

mod gateway_races;
mod placement;
