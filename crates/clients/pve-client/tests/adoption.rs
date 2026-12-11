//! Prove adoption discovery stays inside the configured pool and is read-only.

mod common;

use common::{Fake, SECRET};
use pve_client::{Config, Error, Guard, GuardViolation, PveClient};
use serde_json::json;

#[tokio::test]
async fn lists_only_qemu_members_without_the_configured_tag() {
    let fake = Fake::start().await;
    fake.vm(9002, Some("example;managed"), true)
        .vm(9003, None, true)
        .lxc(9004, None, true)
        .pool(&[9003])
        .on(
            "GET",
            "/pools/compute",
            json!({"members": [
                {"type": "qemu", "vmid": 9001, "node": "node-1"},
                {"type": "qemu", "vmid": 9002, "node": "node-1"},
                {"type": "lxc", "vmid": 9004, "node": "node-1"}
            ]}),
        )
        .vm(9001, None, true)
        .on(
            "GET",
            "/nodes/node-1/qemu/9001/config",
            json!({
                "name": "workstation",
                "tags": "example",
                "cores": 4,
                "memory": "current=4096",
                "scsi0": "local-lvm:vm-9001-disk-0,size=32G",
                "efidisk0": "local-lvm:vm-9001-disk-1,size=4M",
                "net0": "virtio=02:00:00:00:00:01,bridge=vmbr0",
                "ipconfig0": "ip=dhcp",
                "unused0": "local-lvm:vm-9001-disk-2"
            }),
        );
    let mut config = Config::new(&fake.url, "nephos@pve!panel", SECRET).unwrap();
    config.guard = Guard::new("compute", "managed", 10_000).unwrap();
    let client = PveClient::new(config).unwrap();

    let candidates = client.list_adoption_candidates().await.unwrap();
    let [candidate] = candidates.as_slice() else {
        panic!("expected one candidate, got {candidates:?}");
    };
    assert_eq!(candidate.vmid, 9001);
    assert_eq!(candidate.name.as_deref(), Some("workstation"));
    assert_eq!(candidate.node, "node-1");
    assert_eq!(candidate.status, "running");
    assert_eq!(candidate.cores, Some(4));
    assert_eq!(candidate.memory_mib, Some(4096));
    assert_eq!(candidate.disks.len(), 2);
    assert_eq!(
        candidate.disks["scsi0"],
        "local-lvm:vm-9001-disk-0,size=32G"
    );
    assert_eq!(
        candidate.disks["efidisk0"],
        "local-lvm:vm-9001-disk-1,size=4M"
    );
    assert_eq!(candidate.nics.len(), 1);
    assert_eq!(
        candidate.nics["net0"],
        "virtio=02:00:00:00:00:01,bridge=vmbr0"
    );
    let requests = fake.requests();
    assert_eq!(requests[0].query, "type=qemu");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        [
            "/pools/compute",
            "/nodes/node-1/qemu/9001/config",
            "/nodes/node-1/qemu/9001/status/current",
            "/nodes/node-1/qemu/9002/config",
        ]
    );
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn a_discovered_candidate_cannot_pass_the_mutation_guard() {
    let fake = Fake::start().await;
    fake.vm(10001, None, true).pool(&[10001]);
    let client = fake.client();

    let candidates = client.list_adoption_candidates().await.unwrap();
    assert_eq!(candidates[0].vmid, 10001);
    assert!(matches!(
        client.stop_vm(10001).await,
        Err(Error::Guard(GuardViolation::MissingTag { vmid: 10001, .. }))
    ));
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn rejects_a_qemu_member_with_no_valid_node_before_reading_it() {
    let fake = Fake::start().await;
    fake.on(
        "GET",
        "/pools/nephos",
        json!({"members": [{"type": "qemu", "vmid": 9001}]}),
    );

    assert!(matches!(
        fake.client().list_adoption_candidates().await,
        Err(Error::Decode(_))
    ));
    assert_eq!(fake.requests().len(), 1);
}

#[tokio::test]
async fn selected_candidate_reads_only_its_own_config_and_status() {
    let fake = Fake::start().await;
    fake.pool_mixed(&[("qemu", 9100), ("qemu", 9001), ("lxc", 9002)])
        .vm(9001, Some("unmanaged"), false);

    let candidate = fake
        .client()
        .get_adoption_candidate(9001)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(candidate.vmid, 9001);
    assert_eq!(candidate.node, "node-1");
    assert_eq!(candidate.status, "stopped");
    assert_eq!(candidate.cores, Some(2));
    let requests = fake.requests();
    assert_eq!(requests[0].query, "type=qemu");
    assert_eq!(
        requests.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        [
            "/pools/nephos",
            "/nodes/node-1/qemu/9001/config",
            "/nodes/node-1/qemu/9001/status/current",
        ]
    );
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn selected_candidate_rechecks_membership_and_ignores_containers() {
    let fake = Fake::start().await;
    fake.vm(9001, None, true).pool(&[9001]);
    let client = fake.client();
    assert!(client.get_adoption_candidate(9001).await.unwrap().is_some());

    fake.pool_mixed(&[("lxc", 9002)]);
    assert!(client.get_adoption_candidate(9001).await.unwrap().is_none());
    assert!(client.get_adoption_candidate(9002).await.unwrap().is_none());
    let requests = fake.requests();
    assert_eq!(requests.len(), 5);
    assert!(requests[3..].iter().all(|r| r.path == "/pools/nephos"));
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn selected_managed_vm_does_not_read_status() {
    let fake = Fake::start().await;
    fake.pool(&[10001])
        .vm(10001, Some("example;nephos-managed"), true);

    assert!(
        fake.client()
            .get_adoption_candidate(10001)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fake.requests().len(), 2);
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn selected_invalid_vmid_is_refused_without_requests() {
    let fake = Fake::start().await;
    let client = fake.client();
    for vmid in [99, 1_000_000_000] {
        assert!(matches!(
            client.get_adoption_candidate(vmid).await,
            Err(Error::Config(_))
        ));
    }
    assert!(fake.requests().is_empty());
}

#[tokio::test]
async fn selected_candidate_with_invalid_node_is_rejected() {
    let fake = Fake::start().await;
    fake.on(
        "GET",
        "/pools/nephos",
        json!({"members": [{"type": "qemu", "vmid": 9001, "node": "node/1"}]}),
    );

    assert!(matches!(
        fake.client().get_adoption_candidate(9001).await,
        Err(Error::Decode(_))
    ));
    assert_eq!(fake.requests().len(), 1);
    assert!(fake.mutations().is_empty());
}

#[tokio::test]
async fn selected_candidate_propagates_upstream_errors() {
    let fake = Fake::start().await;
    fake.pool(&[9001]).on_status(
        "GET",
        "/nodes/node-1/qemu/9001/config",
        503,
        json!({"message": "unavailable"}),
    );

    assert!(matches!(
        fake.client().get_adoption_candidate(9001).await,
        Err(Error::Api { status: 503, .. })
    ));
    assert_eq!(fake.requests().len(), 2);
    assert!(fake.mutations().is_empty());
}
