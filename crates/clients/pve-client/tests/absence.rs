//! Mock-server tests for the cluster-wide proof that a VMID is absent.

mod common;

use common::Fake;
use pve_client::{Error, GuardViolation, VmidAbsence};
use serde_json::{Value, json};

const VMID: u32 = 10_100;

fn status(quorate: u8, online: [u8; 2]) -> Value {
    json!([
        {"type": "cluster", "name": "example", "quorate": quorate},
        {"type": "node", "name": "node-1", "online": online[0]},
        {"type": "node", "name": "node-2", "online": online[1]}
    ])
}

/// Two online nodes, a free VMID, empty guest lists and no tasks.
async fn healthy() -> Fake {
    let f = Fake::start().await;
    f.on("GET", "/cluster/status", status(1, [1, 1]));
    f.on(
        "GET",
        "/nodes",
        json!([{"node": "node-1", "status": "online"}, {"node": "node-2", "status": "online"}]),
    );
    f.on("GET", "/cluster/nextid", json!(VMID));
    for node in ["node-1", "node-2"] {
        f.on("GET", &format!("/nodes/{node}/qemu"), json!([]));
        f.on("GET", &format!("/nodes/{node}/lxc"), json!([]));
        f.on("GET", &format!("/nodes/{node}/tasks"), json!([]));
    }
    permission(&f, "/vms", "VM.Audit", json!(1));
    permission(&f, "/nodes/node-1", "Sys.Audit", json!(1));
    permission(&f, "/nodes/node-2", "Sys.Audit", json!(true));
    f
}

/// Answer the token's permission on one path; the fake keys on the encoded query.
fn permission(f: &Fake, path: &str, privilege: &str, value: Value) {
    let query = path.replace('/', "%2F");
    f.on(
        "GET",
        &format!("/access/permissions?path={query}"),
        json!({ path: { privilege: value } }),
    );
}

async fn refused(f: &Fake) -> Error {
    f.client()
        .prove_vmid_absent(VMID)
        .await
        .expect_err("absence must not be proven")
}

#[tokio::test]
async fn proven_when_every_read_is_clean() {
    let f = healthy().await;
    assert_eq!(
        f.client().prove_vmid_absent(VMID).await.unwrap(),
        VmidAbsence::Proven
    );
    let tasks: Vec<_> = f
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/tasks"))
        .collect();
    assert_eq!(tasks.len(), 2, "every node is asked for tasks");
    assert!(
        tasks
            .iter()
            .all(|r| r.query.contains(&format!("vmid={VMID}")))
    );
    assert!(tasks.iter().all(|r| r.query.contains("source=active")));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn guest_found_when_nextid_reports_the_vmid_in_use() {
    let f = healthy().await;
    f.on_status(
        "GET",
        "/cluster/nextid",
        400,
        json!({"data": null, "message": "Parameter verification failed.",
               "errors": {"vmid": format!("VM {VMID} already exists")}}),
    );
    assert_eq!(
        f.client().prove_vmid_absent(VMID).await.unwrap(),
        VmidAbsence::GuestFound
    );
}

#[tokio::test]
async fn guest_found_in_a_node_qemu_or_lxc_list() {
    for (node, kind) in [("node-1", "qemu"), ("node-2", "lxc")] {
        let f = healthy().await;
        f.on(
            "GET",
            &format!("/nodes/{node}/{kind}"),
            json!([{"vmid": 10_001}, {"vmid": VMID.to_string()}]),
        );
        assert_eq!(
            f.client().prove_vmid_absent(VMID).await.unwrap(),
            VmidAbsence::GuestFound,
            "{node} {kind}"
        );
    }
}

#[tokio::test]
async fn active_task_names_the_node() {
    let f = healthy().await;
    f.on(
        "GET",
        "/nodes/node-2/tasks",
        json!([{"upid": "UPID:node-2:1:2:3:vzcreate:10100:u@pve:", "type": "vzcreate"}]),
    );
    assert_eq!(
        f.client().prove_vmid_absent(VMID).await.unwrap(),
        VmidAbsence::TaskActive {
            node: "node-2".into()
        }
    );
}

#[tokio::test]
async fn refused_without_quorum() {
    let f = healthy().await;
    f.on("GET", "/cluster/status", status(0, [1, 1]));
    assert!(matches!(refused(&f).await, Error::Decode(_)));
    assert!(f.requests().iter().all(|r| r.path != "/cluster/nextid"));
}

#[tokio::test]
async fn refused_when_a_node_is_offline() {
    let f = healthy().await;
    f.on("GET", "/cluster/status", status(1, [1, 0]));
    assert!(matches!(refused(&f).await, Error::Decode(m) if m.contains("node-2")));
    let f = healthy().await;
    f.on(
        "GET",
        "/nodes",
        json!([{"node": "node-1", "status": "online"}, {"node": "node-2", "status": "offline"}]),
    );
    assert!(matches!(refused(&f).await, Error::Decode(m) if m.contains("node-2")));
}

#[tokio::test]
async fn refused_when_status_and_node_list_disagree() {
    let f = healthy().await;
    f.on(
        "GET",
        "/nodes",
        json!([{"node": "node-1", "status": "online"}]),
    );
    assert!(matches!(refused(&f).await, Error::Decode(_)));
    let f = healthy().await;
    f.on("GET", "/nodes", json!([]));
    assert!(matches!(refused(&f).await, Error::Decode(_)));
}

#[tokio::test]
async fn refused_when_a_node_does_not_answer() {
    for path in [
        "/nodes/node-2/qemu",
        "/nodes/node-1/lxc",
        "/nodes/node-2/tasks",
    ] {
        let f = healthy().await;
        f.on_status("GET", path, 500, json!({"message": "connection refused"}));
        assert!(
            matches!(refused(&f).await, Error::Decode(m) if m.contains("could not read")),
            "{path}"
        );
    }
}

#[tokio::test]
async fn refused_when_a_guest_list_cannot_be_trusted() {
    for body in [
        json!([{"name": "no-vmid"}]),
        json!([{"vmid": "abc"}]),
        json!({}),
    ] {
        let f = healthy().await;
        f.on("GET", "/nodes/node-1/qemu", body);
        assert!(matches!(refused(&f).await, Error::Decode(_)));
    }
}

#[tokio::test]
async fn refused_when_nextid_cannot_decide() {
    let f = healthy().await;
    f.on_status("GET", "/cluster/nextid", 500, json!({"message": "boom"}));
    assert!(matches!(refused(&f).await, Error::Api { .. }));
}

#[tokio::test]
async fn refused_below_the_nephos_range() {
    let f = healthy().await;
    assert!(matches!(
        f.client().prove_vmid_absent(100).await,
        Err(Error::Guard(GuardViolation::VmidOutOfRange { .. }))
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn refused_when_the_token_cannot_audit_a_node_or_the_guests() {
    for (path, privilege, value) in [
        ("/nodes/node-1", "Sys.Audit", json!(0)),
        ("/nodes/node-2", "Sys.Audit", Value::Null),
        ("/nodes/node-2", "Other.Audit", json!(1)),
        ("/vms", "VM.Audit", json!(0)),
        ("/vms", "VM.PowerMgmt", json!(1)),
    ] {
        let f = healthy().await;
        permission(&f, path, privilege, value);
        assert!(
            matches!(refused(&f).await, Error::Decode(m) if m.contains("lacks")),
            "{path} {privilege}"
        );
        assert!(
            f.requests().iter().all(|r| !r.path.ends_with("/tasks")),
            "no task list is trusted without Sys.Audit ({path})"
        );
    }
}

#[tokio::test]
async fn refused_when_the_permissions_cannot_be_read() {
    for path in ["%2Fvms", "%2Fnodes%2Fnode-2"] {
        let f = healthy().await;
        f.on_status(
            "GET",
            &format!("/access/permissions?path={path}"),
            500,
            json!({"message": "boom"}),
        );
        assert!(
            matches!(refused(&f).await, Error::Decode(m) if m.contains("could not read")),
            "{path}"
        );
    }
}
