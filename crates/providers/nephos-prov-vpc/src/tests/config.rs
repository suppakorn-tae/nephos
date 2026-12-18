//! Tests for the `NEPHOS_EVPN_CONTROLLER` setting.

use crate::{DEFAULT_EVPN_CONTROLLER, EVPN_CONTROLLER_VAR, evpn_controller_from_lookup};

fn read(value: Option<&str>) -> Result<String, crate::InvalidController> {
    let value = value.map(str::to_owned);
    evpn_controller_from_lookup(|var| {
        assert_eq!(var, EVPN_CONTROLLER_VAR);
        value.clone()
    })
}

#[test]
fn the_variable_is_named_nephos_evpn_controller() {
    assert_eq!(EVPN_CONTROLLER_VAR, "NEPHOS_EVPN_CONTROLLER");
}

#[test]
fn unset_keeps_the_current_default() {
    assert_eq!(DEFAULT_EVPN_CONTROLLER, "evpn-controller-1");
    assert_eq!(read(None).unwrap(), "evpn-controller-1");
}

#[test]
fn a_set_name_is_used() {
    assert_eq!(read(Some("evpn1")).unwrap(), "evpn1");
    assert_eq!(read(Some("lab_ctl.2")).unwrap(), "lab_ctl.2");
}

#[test]
fn empty_blank_and_malformed_values_fail_closed() {
    let too_long = "a".repeat(65);
    for bad in [
        "", " ", " evpn1", "evpn1 ", "a,b", "a/b", "ev pn", "évpn", &too_long,
    ] {
        let err = read(Some(bad)).unwrap_err();
        assert_eq!(err.value, bad);
        assert!(err.to_string().contains("NEPHOS_EVPN_CONTROLLER"));
    }
}
