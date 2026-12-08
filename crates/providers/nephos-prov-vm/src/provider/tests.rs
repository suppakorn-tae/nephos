//! Unit tests for the VM provider's helpers.

use super::*;
use crate::CpuType;
use crate::spec::DesiredPower;
use nephos_core::condition::Condition;
use nephos_core::ids::{ProjectId, ResourceId};
use nephos_core::kinds::Kind;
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
