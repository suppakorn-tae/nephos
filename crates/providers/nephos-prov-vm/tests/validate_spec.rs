//! Size-bound edge cases of `VmProvider::validate_spec` (issue #203): memory
//! up to 1 TiB and boot disk up to 64 TiB pass the bound check, one unit over
//! is refused with the bound message.

use nephos_core::ids::ProjectId;
use nephos_prov_vm::{CpuType, DesiredPower, VmProvider, VmSpec};
use nephos_store::{Database, TestDatabase};
use uuid::Uuid;

fn spec(memory_mib: u64, boot_disk_gib: u64) -> VmSpec {
    VmSpec {
        project_id: ProjectId::new(),
        image_build_id: Some(Uuid::now_v7()),
        subnet_id: Uuid::now_v7(),
        shape_id: None,
        vcpu: 2,
        memory_mib,
        boot_disk_gib,
        boot_storage_class_id: Uuid::now_v7(),
        cpu_type: CpuType::X86_64_V3,
        cpu_limit: None,
        cpu_units: None,
        login_user: "debian".to_owned(),
        password_login: false,
        package_upgrade: true,
        serial_console: true,
        pinned_host_id: None,
        desired_power: DesiredPower::Running,
        backup_schedule: None,
        security_group_ids: Vec::new(),
    }
}

// Each test opens its own database: `test` is declared before `db`, so the
// database handle outlives the pool, as the harness requires. The test
// returns early when no test Postgres is reachable.

#[tokio::test]
async fn memory_at_1_tib_is_within_bounds() {
    let Ok(test) = TestDatabase::new().await else {
        return;
    };
    let Ok(db) = Database::connect(test.url()).await else {
        return;
    };
    // The bound accepts 1 TiB; on the empty database the check then stops at
    // the missing subnet, which proves the bound check let it through.
    let err = VmProvider::validate_spec(db.pool(), &spec(1_048_576, 20), None)
        .await
        .expect_err("no subnet in the empty database");
    assert_eq!(err.reason, "the subnet does not exist");
}

#[tokio::test]
async fn disk_at_64_tib_is_within_bounds() {
    let Ok(test) = TestDatabase::new().await else {
        return;
    };
    let Ok(db) = Database::connect(test.url()).await else {
        return;
    };
    let err = VmProvider::validate_spec(db.pool(), &spec(2048, 65_536), None)
        .await
        .expect_err("no subnet in the empty database");
    assert_eq!(err.reason, "the subnet does not exist");
}

#[tokio::test]
async fn memory_over_1_tib_is_refused() {
    let Ok(test) = TestDatabase::new().await else {
        return;
    };
    let Ok(db) = Database::connect(test.url()).await else {
        return;
    };
    let err = VmProvider::validate_spec(db.pool(), &spec(1_048_577, 20), None)
        .await
        .expect_err("1 TiB + 1 MiB is over the bound");
    assert_eq!(err.reason, "memory must be between 256 MiB and 1 TiB");
}

#[tokio::test]
async fn disk_over_64_tib_is_refused() {
    let Ok(test) = TestDatabase::new().await else {
        return;
    };
    let Ok(db) = Database::connect(test.url()).await else {
        return;
    };
    let err = VmProvider::validate_spec(db.pool(), &spec(2048, 65_537), None)
        .await
        .expect_err("64 TiB + 1 GiB is over the bound");
    assert_eq!(err.reason, "the boot disk must be between 1 GiB and 64 TiB");
}
