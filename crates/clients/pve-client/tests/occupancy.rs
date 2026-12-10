//! Mock-server tests for guarded cluster-wide VMID occupancy.

mod common;

use axum::http::Method;
use common::Fake;
use pve_client::{Error, GuardViolation, VmidOccupancy};
use serde_json::{Value, json};

const VMID: u32 = 10_100;
const STATUS: &str = "/cluster/status";
const NEXTID: &str = "/cluster/nextid";

async fn quorate_cluster() -> Fake {
    let f = Fake::start().await;
    f.on(
        "GET",
        STATUS,
        json!([
            {"type": "cluster", "name": "example", "quorate": 1},
            {"type": "node", "name": "node-1", "online": 1},
            {"type": "node", "name": "node-2", "online": 0}
        ]),
    );
    f
}

#[tokio::test]
async fn occupancy_free_when_nextid_accepts_the_vmid() {
    let f = quorate_cluster().await;
    f.on_seq("GET", NEXTID, vec![json!(VMID), json!(VMID.to_string())]);
    let c = f.client();
    for _ in 0..2 {
        assert_eq!(c.vmid_occupancy(VMID).await.unwrap(), VmidOccupancy::Free);
    }
    let requests = f.requests();
    assert_eq!(requests.len(), 4);
    let query = format!("vmid={VMID}");
    for [status, nextid] in requests.as_chunks::<2>().0 {
        assert_eq!(status.method, Method::GET);
        assert_eq!(status.path, STATUS);
        assert_eq!(nextid.method, Method::GET);
        assert_eq!(nextid.path, NEXTID);
        assert_eq!(nextid.query, query);
        assert!(!status.auth.is_empty());
        assert_eq!(nextid.auth, status.auth);
    }
}

#[tokio::test]
async fn occupancy_occupied_when_nextid_says_already_exists() {
    let f = quorate_cluster().await;
    let c = f.client();
    for conflict in [
        format!("VM {VMID} already exists"),
        format!("guest ID {VMID} is already in use"),
    ] {
        f.on_status(
            "GET",
            NEXTID,
            400,
            json!({"data": null, "message": "Parameter verification failed.", "errors": {"vmid": conflict}}),
        );
        assert_eq!(
            c.vmid_occupancy(VMID).await.unwrap(),
            VmidOccupancy::Occupied
        );
    }
}

#[tokio::test]
async fn occupancy_errors_on_other_400() {
    for field_error in [
        "VMID is outside the configured range".into(),
        format!("VM {} already exists", VMID + 1),
    ] {
        assert_rejected_bad_request(
            json!({"data": null, "message": "Parameter verification failed.", "errors": {"vmid": field_error}}),
        ).await;
    }
}

async fn assert_rejected_bad_request(body: Value) {
    let f = quorate_cluster().await;
    f.on_status("GET", NEXTID, 400, body);
    assert!(matches!(
        f.client().vmid_occupancy(VMID).await,
        Err(Error::Api { status: 400, message }) if message == "VMID occupancy request failed"
    ));
}

#[tokio::test]
async fn occupancy_rejects_conflict_json_embedded_in_a_400_message() {
    let suffix = json!({"vmid": format!("VM {VMID} already exists")});
    assert_rejected_bad_request(
        json!({"message": format!("Parameter verification failed. {suffix}"), "data": null}),
    )
    .await;
}

#[tokio::test]
async fn occupancy_rejects_matching_data_with_errors() {
    let f = quorate_cluster().await;
    f.on_status(
        "GET",
        NEXTID,
        200,
        json!({"data": VMID, "errors": {"vmid": format!("VM {VMID} already exists")}}),
    );
    assert!(matches!(
        f.client().vmid_occupancy(VMID).await,
        Err(Error::Decode(message)) if message == "invalid VMID occupancy response"
    ));
}

#[tokio::test]
async fn occupancy_rejects_array_success_envelope() {
    let f = quorate_cluster().await;
    f.on_status("GET", NEXTID, 200, json!([VMID]));
    assert!(matches!(
        f.client().vmid_occupancy(VMID).await,
        Err(Error::Decode(message)) if message == "invalid VMID occupancy response"
    ));
}

#[tokio::test]
async fn occupancy_rejects_array_conflict_envelope() {
    assert_rejected_bad_request(
        json!([null, "Parameter verification failed.", {"vmid": format!("VM {VMID} already exists")}]),
    ).await;
}

#[tokio::test]
async fn occupancy_rejects_array_conflict_errors() {
    assert_rejected_bad_request(
        json!({"data": null, "message": "Parameter verification failed.", "errors": [format!("VM {VMID} already exists")]}),
    ).await;
}

#[tokio::test]
async fn occupancy_errors_when_nextid_returns_a_different_vmid() {
    let f = quorate_cluster().await;
    f.on("GET", NEXTID, json!(VMID + 1));
    assert!(matches!(
        f.client().vmid_occupancy(VMID).await,
        Err(Error::Decode(message)) if message == "nextid did not return the requested VMID"
    ));
}

#[tokio::test]
async fn occupancy_errors_when_not_quorate() {
    let f = Fake::start().await;
    f.on(
        "GET",
        STATUS,
        json!([{"type": "cluster", "name": "example", "quorate": 0}]),
    );
    assert!(matches!(
        f.client().vmid_occupancy(VMID).await,
        Err(Error::Decode(message)) if message.contains("quorum")
    ));
    let requests = f.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, STATUS);
}

#[tokio::test]
async fn occupancy_errors_on_http_failure() {
    let f = quorate_cluster().await;
    let c = f.client();
    for code in [403, 500] {
        f.on_status(
            "GET",
            NEXTID,
            code,
            json!({"message": "cannot read example-guest on node-2 in example-pool with example-tag"}),
        );
        assert!(matches!(
            c.vmid_occupancy(VMID).await,
            Err(Error::Api { status, message }) if status == code && message == "VMID occupancy request failed"
        ));
    }
}

#[tokio::test]
async fn occupancy_errors_on_decode_failure() {
    let f = quorate_cluster().await;
    f.on(
        "GET",
        NEXTID,
        json!({"name": "example-guest", "node": "node-2"}),
    );
    assert!(matches!(
        f.client().vmid_occupancy(VMID).await,
        Err(Error::Decode(message)) if message == "nextid did not return the requested VMID"
    ));
}

#[tokio::test]
async fn occupancy_rejects_vmid_below_range_without_http() {
    let f = Fake::start().await;
    assert!(matches!(
        f.client().vmid_occupancy(9_999).await,
        Err(Error::Guard(GuardViolation::VmidOutOfRange {
            vmid: 9_999,
            min: 10_000,
        }))
    ));
    assert!(f.requests().is_empty());
}
