//! Console tickets (VM-07, VM-09): guarded, and the ticket never leaks.

mod common;

use common::{Fake, UPID};
use pve_client::{Error, GuardViolation};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");

async fn ready() -> Fake {
    let f = Fake::start().await;
    f.vm(10_001, TAG, true).pool(&[10_001]);
    f
}

#[tokio::test]
async fn term_ticket_opens_a_serial_port() {
    let f = ready().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/termproxy",
        json!({"user": "nephos@pve!panel", "ticket": "PVEVNC:secret", "port": 5900, "upid": UPID}),
    );
    let c = f.client();
    let ticket = c.term_ticket(10_001, Some(0)).await.unwrap();
    assert_eq!(ticket.port(), 5900);
    assert_eq!(ticket.ticket(), "PVEVNC:secret");
    assert_eq!(ticket.user(), "nephos@pve!panel");
    assert!(ticket.upid().is_some());
    assert!(!format!("{ticket:?}").contains("secret"));
    assert_eq!(f.mutations()[0].body, "serial=serial0");

    // no serial port: the default display
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/termproxy",
        json!({"user": "nephos@pve!panel", "ticket": "PVEVNC:secret", "port": 5901}),
    );
    let ticket = c.term_ticket(10_001, None).await.unwrap();
    assert!(ticket.upid().is_none());
    assert_eq!(f.mutations()[1].body, "");
}

#[tokio::test]
async fn vnc_ticket_asks_for_a_websocket_and_keeps_the_password_secret() {
    let f = ready().await;
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/vncproxy",
        json!({
            "user": "nephos@pve!panel",
            "ticket": "PVEVNC:secret",
            "password": "vnc-pass",
            "cert": "-----BEGIN CERTIFICATE-----",
            "port": 5900,
            "upid": UPID
        }),
    );
    let ticket = f.client().vnc_ticket(10_001).await.unwrap();
    assert_eq!(ticket.password(), Some("vnc-pass"));
    assert!(ticket.cert().is_some());
    assert!(!format!("{ticket:?}").contains("vnc-pass"));
    assert_eq!(f.mutations()[0].body, "websocket=1");
}

#[tokio::test]
async fn bad_serial_and_guarded_vms_send_nothing() {
    let f = ready().await;
    let c = f.client();
    assert!(matches!(
        c.term_ticket(10_001, Some(4)).await,
        Err(Error::Config(_))
    ));
    assert!(matches!(
        c.term_ticket(100, None).await,
        Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
    ));
    assert!(matches!(
        c.vnc_ticket(100).await,
        Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn an_untagged_vm_gets_no_ticket() {
    let f = Fake::start().await;
    f.vm(10_001, Some("web"), true).pool(&[10_001]);
    let err = f.client().vnc_ticket(10_001).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::MissingTag { .. })
    ));
    assert!(f.mutations().is_empty());
}
