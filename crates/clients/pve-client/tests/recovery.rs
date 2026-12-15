//! Mocked credential isolation and ownership checks for stranded clone cleanup.

mod common;

use std::time::Duration;

use common::{Fake, SECRET};
use pve_client::{Config, Error, PveClient};
use serde_json::json;

const SOURCE: u32 = 10001;
const TARGET: u32 = 10002;
const NAME: &str = "nephos-test-reserved-10002";
const MARKER: &str = "nephos-create-token=0190e0a0-0000-7000-8000-000000000001";
const GUEST: &str = "/nodes/node-1/qemu/10002";
const TARGET_CONFIG: &str = "/nodes/node-1/qemu/10002/config";
const TASK: &str = "UPID:node-1:00000001:00000001:00000001:qmdestroy:10002:recovery@pve!cleanup:";
const PERMISSIONS: &str = "/access/permissions";
const RECOVERY_AUTH: &str = "PVEAPIToken=recovery@pve!cleanup=recovery-secret";

async fn stranded() -> Fake {
    let fake = Fake::start().await;
    fake.on(
        "GET",
        "/pools/nephos",
        json!({"members":[
            {"type":"qemu","vmid":SOURCE,"node":"node-1"}
        ]}),
    );
    fake.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({
            "tags": pve_client::DEFAULT_TAG, "description": MARKER
        }),
    );
    fake.on("GET", "/nodes/node-1/tasks", json!([]));
    fake.on(
        "GET",
        "/cluster/status",
        json!([{"type":"cluster","quorate":1}]),
    );
    fake.on_status(
        "GET",
        "/cluster/nextid",
        400,
        json!({
            "data": null, "message": "Parameter verification failed.",
            "errors": {"vmid": "VM 10002 already exists"}
        }),
    );
    fake.on("GET", PERMISSIONS, json!({"/pool": {"Pool.Audit": 1}}));
    fake.on(
        "GET",
        "/cluster/resources",
        json!([
            {"type":"qemu","vmid":TARGET,"node":"node-1"}
        ]),
    );
    fake.on(
        "GET",
        TARGET_CONFIG,
        json!({"name": NAME, "tags": pve_client::DEFAULT_TAG, "description": MARKER}),
    );
    fake
}

async fn reclaim(client: &PveClient) -> pve_client::Result<()> {
    client
        .reclaim_clone("node-1", SOURCE, TARGET, NAME, Duration::from_secs(1))
        .await
}

#[test]
fn recovery_configuration_requires_a_distinct_valid_token_and_redacts_the_secret() {
    let config = Config::new("http://127.0.0.1:8006", "nephos@pve!panel", SECRET).unwrap();
    for id in ["invalid", "nephos@pve!panel"] {
        assert!(config.clone().with_recovery_token(id, SECRET).is_err());
    }
    let invalid = config
        .clone()
        .with_recovery_token("recovery@pve!cleanup", "bad\nsecret")
        .unwrap();
    assert!(matches!(PveClient::new(invalid), Err(Error::Config(_))));
    let client = PveClient::new(
        config
            .with_recovery_token("recovery@pve!cleanup", "private-recovery-value")
            .unwrap(),
    )
    .unwrap();
    assert!(!format!("{client:?}").contains("private-recovery-value"));
}

#[tokio::test]
async fn ordinary_delete_keeps_the_primary_token_and_reclaim_uses_the_recovery_token() {
    let f = stranded().await;
    f.on("DELETE", "/nodes/node-1/qemu/10001", json!(common::UPID));
    f.on("DELETE", GUEST, json!(TASK));
    f.on(
        "GET",
        &format!("/nodes/node-1/tasks/{TASK}/status"),
        json!({"status":"stopped","exitstatus":"OK"}),
    );
    let client = f.recovery_client();
    assert!(client.delete_vm(TARGET).await.unwrap().is_none());
    client.delete_vm(SOURCE).await.unwrap().unwrap();
    assert_eq!(
        f.mutations()[0].auth,
        format!("PVEAPIToken=nephos@pve!panel={SECRET}")
    );

    reclaim(&client).await.unwrap();
    f.on("GET", "/cluster/nextid", json!(TARGET));
    reclaim(&client).await.unwrap();
    let writes = f.mutations();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[1].path, GUEST);
    assert_eq!(writes[1].auth, RECOVERY_AUTH);
    assert!(writes[1].query.is_empty());
    assert!(f.requests().iter().any(|req| req.path.ends_with("/status")
        && req.path.contains("/tasks/")
        && req.auth == RECOVERY_AUTH));
}

#[tokio::test]
async fn missing_credentials_locks_and_different_reservations_fail_closed() {
    let f = stranded().await;
    let missing = reclaim(&f.client()).await.unwrap_err();
    assert!(
        matches!(missing, Error::RecoveryUnavailable { ref node, vmid: TARGET } if node == "node-1")
    );
    let client = f.recovery_client();
    for config in [
        json!({"name":"another-build","tags":pve_client::DEFAULT_TAG,"description":MARKER}),
        json!({"name":NAME,"tags":pve_client::DEFAULT_TAG,"description":"another-owner"}),
        json!({"name":NAME,"tags":"custom","description":MARKER}),
    ] {
        f.on("GET", TARGET_CONFIG, config);
        assert!(matches!(reclaim(&client).await, Err(Error::Guard(_))));
    }
    f.on(
        "GET",
        TARGET_CONFIG,
        json!({
            "name":NAME,"tags":pve_client::DEFAULT_TAG,"description":MARKER,"lock":"clone"
        }),
    );
    let blocked = reclaim(&client).await.unwrap_err();
    assert!(
        matches!(blocked, Error::OperatorLockRequired { ref node, vmid: TARGET, ref lock }
            if node == "node-1" && lock == "clone"),
        "{blocked}"
    );
    assert!(blocked.to_string().contains("node-1 VMID 10002"));
    f.on(
        "GET",
        "/cluster/resources",
        json!([
            {"type":"qemu","vmid":TARGET,"node":"node-1","pool":"some-other-pool"}
        ]),
    );
    assert!(matches!(reclaim(&client).await, Err(Error::Guard(_))));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn snapshot_clone_recovery_requires_the_exact_restore_marker() {
    let f = stranded().await;
    let client = f.recovery_client();
    let restore = uuid::Uuid::now_v7();
    assert!(matches!(
        client
            .reclaim_snapshot_clone("node-1", SOURCE, TARGET, restore)
            .await,
        Err(Error::Guard(_))
    ));
    f.on(
        "GET",
        TARGET_CONFIG,
        json!({
            "tags":pve_client::DEFAULT_TAG,"description":format!("nephos-uid-{restore}")
        }),
    );
    f.on("DELETE", GUEST, json!(TASK));
    let task = client
        .reclaim_snapshot_clone("node-1", SOURCE, TARGET, restore)
        .await
        .unwrap();
    assert_eq!(task.unwrap().as_str(), TASK);
    assert_eq!(f.mutations()[0].auth, RECOVERY_AUTH);
}

#[tokio::test]
async fn a_missing_pool_field_needs_complete_pool_visibility() {
    let f = stranded().await;
    let client = f.recovery_client();
    f.on("DELETE", GUEST, json!(TASK));
    // The inventory is ACL-filtered: a guest in a pool the token cannot audit
    // arrives without its `pool`. That must not read as unpooled.
    for permissions in [
        json!({}),
        json!({"/pool": {}}),
        json!({"/pool": {"Pool.Audit": 0}}),
    ] {
        f.on("GET", PERMISSIONS, permissions);
        assert!(matches!(reclaim(&client).await, Err(Error::Guard(_))));
        assert!(f.mutations().is_empty());
    }
    f.on_status("GET", PERMISSIONS, 500, json!({"data": null}));
    assert!(reclaim(&client).await.is_err());
    assert!(f.mutations().is_empty());
    f.on("GET", PERMISSIONS, json!({"/pool": {"Pool.Audit": 1}}));
    f.on(
        "GET",
        &format!("/nodes/node-1/tasks/{TASK}/status"),
        json!({"status":"stopped","exitstatus":"OK"}),
    );
    reclaim(&client).await.unwrap();
    assert_eq!(f.mutations().len(), 1);
}
