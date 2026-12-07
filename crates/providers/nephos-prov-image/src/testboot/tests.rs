//! Unit tests for the pure parts of the test boot: labelling, naming, and
//! per-distro package commands (issue #40).

use super::{package_command, parse_package_line, test_vm_name};
use crate::builds::{TestResult, TestSignals};

#[test]
fn test_vm_name_carries_the_vmid() {
    assert_eq!(test_vm_name(100), "nephos-test-boot-100");
    assert_eq!(test_vm_name(10_500), "nephos-test-boot-10500");
}

#[test]
fn package_command_picks_the_distro_tool() {
    assert_eq!(
        package_command("ubuntu"),
        Some(vec![
            "dpkg-query".to_owned(),
            "-W".to_owned(),
            "-f".to_owned(),
            "${binary:Package} ${binary:Version}\n".to_owned(),
        ])
    );
    assert_eq!(package_command("debian"), package_command("ubuntu"));
    assert_eq!(
        package_command("rocky"),
        Some(vec![
            "rpm".to_owned(),
            "-qa".to_owned(),
            "--queryformat".to_owned(),
            "%{NAME} %{VERSION}-%{RELEASE}\n".to_owned(),
        ])
    );
    assert_eq!(package_command("opensuse"), None);
    assert_eq!(package_command(""), None);
}

#[test]
fn parse_package_line_splits_name_and_version() {
    assert_eq!(
        parse_package_line("linux 6.8.0-45"),
        Some(serde_json::json!({ "name": "linux", "version": "6.8.0-45" }))
    );
    assert_eq!(parse_package_line(""), None);
    assert_eq!(parse_package_line("lonely"), None);
}

#[test]
fn signals_label_full_only_when_everything_answers() {
    assert_eq!(
        TestSignals {
            booted: true,
            console: true,
            agent: true,
            cloud_init: true,
        }
        .label(),
        TestResult::Full
    );
}

#[test]
fn signals_label_basic_when_one_guest_service_stays_silent() {
    assert_eq!(
        TestSignals {
            booted: true,
            console: true,
            agent: false,
            cloud_init: true,
        }
        .label(),
        TestResult::Basic
    );
    assert_eq!(
        TestSignals {
            booted: true,
            console: true,
            agent: true,
            cloud_init: false,
        }
        .label(),
        TestResult::Basic
    );
}

#[test]
fn signals_label_failed_when_it_does_not_even_boot() {
    assert_eq!(
        TestSignals {
            booted: false,
            console: true,
            agent: true,
            cloud_init: true,
        }
        .label(),
        TestResult::Failed
    );
    assert_eq!(
        TestSignals {
            booted: true,
            console: false,
            agent: true,
            cloud_init: true,
        }
        .label(),
        TestResult::Failed
    );
}
