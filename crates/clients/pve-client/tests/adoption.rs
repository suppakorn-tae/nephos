//! Prove adoption discovery stays inside the configured pool and is read-only.

mod common;
#[path = "adoption/prepare.rs"]
mod prepare;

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

const SOURCE_UUID: &str = "12345678-1234-4234-8234-123456789abc";
const DIGEST: &str = "0123456789abcdef0123456789abcdef01234567";

const SOURCE_CONFIG: &str = "/nodes/node-1/qemu/9001/config?current=1";
const SOURCE_STATUS: &str = "/nodes/node-1/qemu/9001/status/current";
const SOURCE_SHUTDOWN: &str = "/nodes/node-1/qemu/9001/status/shutdown";
const SOURCE_STOP: &str = "/nodes/node-1/qemu/9001/status/stop";
const SOURCE_DELETE: &str = "/nodes/node-1/qemu/9001";
const STOP_TASK: &str = "UPID:node-1:1:2:3:qmstop:9001:nephos@pve!panel:";
const DELETE_TASK: &str = "UPID:node-1:1:2:4:qmdestroy:9001:nephos@pve!panel:";

fn retirement_source_config() -> serde_json::Value {
    json!({"smbios1": format!("uuid={SOURCE_UUID}"), "digest": DIGEST})
}

fn retirement_copy_config() -> serde_json::Value {
    json!({"smbios1": format!("uuid={COPY_UUID}"), "vmgenid": COPY_GENID, "tags": "nephos-managed"})
}

async fn retirement_fake() -> (Fake, pve_client::ConfirmedAdoptionSource) {
    let f = Fake::start().await;
    f.pool(&[9001, 10001])
        .vm(9001, None, true)
        .on("GET", SOURCE_CONFIG, retirement_source_config())
        .on("GET", COPY_CONFIG, retirement_copy_config())
        .on(
            "POST",
            SOURCE_SHUTDOWN,
            json!("UPID:node-1:1:2:2:qmshutdown:9001:nephos@pve!panel:"),
        )
        .on("POST", SOURCE_STOP, json!(STOP_TASK))
        .on("DELETE", SOURCE_DELETE, json!(DELETE_TASK));
    for task in [STOP_TASK, DELETE_TASK] {
        f.on(
            "GET",
            &format!("/nodes/node-1/tasks/{task}/status"),
            json!({"status": "stopped", "exitstatus": "OK"}),
        );
    }
    (
        f,
        pve_client::ConfirmedAdoptionSource {
            source_vmid: 9001,
            source_identity: clone_request().source_identity,
            copy_vmid: 10001,
            copy_identity: copy_identity(),
        },
    )
}

#[tokio::test]
async fn retirement_stops_then_deletes_only_the_verified_source() {
    let (f, req) = retirement_fake().await;
    let client = f.client();
    let stop = client.stop_adoption_source(&req).await.unwrap().unwrap();
    assert_eq!(stop.as_str(), STOP_TASK);
    client
        .wait_task(&stop, std::time::Duration::from_secs(1))
        .await
        .unwrap();
    f.vm(9001, None, false);
    assert!(client.stop_adoption_source(&req).await.unwrap().is_none());
    let delete = client.delete_adoption_source(&req).await.unwrap().unwrap();
    assert_eq!(delete.as_str(), DELETE_TASK);
    client
        .wait_task(&delete, std::time::Duration::from_secs(1))
        .await
        .unwrap();
    f.pool(&[10001]);
    assert!(client.delete_adoption_source(&req).await.is_err());

    let mutations = f.mutations();
    let [stop, delete] = mutations.as_slice() else {
        panic!("expected stop and delete")
    };
    assert_eq!(
        (stop.method.as_str(), stop.path.as_str()),
        ("POST", SOURCE_STOP)
    );
    assert_eq!(
        (delete.method.as_str(), delete.path.as_str()),
        ("DELETE", SOURCE_DELETE)
    );
    assert_eq!(delete.query, "purge=1&destroy-unreferenced-disks=1");
    let requests = f.requests();
    for (index, request) in requests
        .iter()
        .enumerate()
        .filter(|(_, r)| r.method != "GET")
    {
        let reads = &requests[index - 4..index];
        assert_eq!(reads[0].path, "/pools/nephos");
        assert_eq!(reads[1].path, "/nodes/node-1/qemu/10001/config");
        assert_eq!(reads[1].query, "current=1");
        assert_eq!(reads[2].path, SOURCE_STATUS);
        assert_eq!(reads[3].path, "/nodes/node-1/qemu/9001/config");
        assert_eq!(reads[3].query, "current=1");
        assert!(request.body.is_empty());
    }
}

#[tokio::test]
async fn retirement_shutdown_and_fallback_stop_each_check_the_source() {
    let (f, req) = retirement_fake().await;
    let client = f.client();
    assert!(
        client
            .shutdown_adoption_source(&req, 30)
            .await
            .unwrap()
            .is_some()
    );
    assert!(client.stop_adoption_source(&req).await.unwrap().is_some());
    let mutations = f.mutations();
    let [shutdown, stop] = mutations.as_slice() else {
        panic!("expected shutdown and stop")
    };
    assert_eq!(shutdown.method, "POST");
    assert_eq!(shutdown.path, SOURCE_SHUTDOWN);
    assert_eq!(shutdown.body, "timeout=30");
    assert_eq!(stop.method, "POST");
    assert_eq!(stop.path, SOURCE_STOP);
}

#[tokio::test]
async fn retirement_refuses_changed_or_ambiguous_guests_without_further_writes() {
    for scenario in [
        "source_missing",
        "copy_missing",
        "source_uuid",
        "source_digest",
        "copy_uuid",
        "copy_genid",
        "source_tagged",
        "config_lock",
        "status_lock",
        "ambiguous",
        "same_guest",
        "still_running",
    ] {
        let (f, mut req) = retirement_fake().await;
        let client = f.client();
        assert!(client.stop_adoption_source(&req).await.unwrap().is_some());
        f.vm(9001, None, scenario == "still_running");
        let mut source = retirement_source_config();
        let mut copy = retirement_copy_config();
        match scenario {
            "source_missing" => {
                f.pool(&[10001]);
            }
            "copy_missing" => {
                f.pool(&[9001]);
            }
            "source_uuid" => source["smbios1"] = json!(format!("uuid={COPY_UUID}")),
            "source_digest" => source["digest"] = json!("0".repeat(40)),
            "copy_uuid" => copy["smbios1"] = json!(format!("uuid={SOURCE_UUID}")),
            "copy_genid" => copy["vmgenid"] = json!(SOURCE_UUID),
            "source_tagged" => source["tags"] = json!("nephos-managed"),
            "config_lock" => source["lock"] = json!("backup"),
            "status_lock" => {
                f.on(
                    "GET",
                    SOURCE_STATUS,
                    json!({"status": "stopped", "lock": "backup"}),
                );
            }
            "ambiguous" => {
                f.pool(&[9001, 10001, 9001]);
            }
            "same_guest" => req.copy_vmid = req.source_vmid,
            "still_running" => {}
            _ => unreachable!(),
        }
        f.on("GET", SOURCE_CONFIG, source)
            .on("GET", COPY_CONFIG, copy);
        assert!(
            client.delete_adoption_source(&req).await.is_err(),
            "{scenario}"
        );
        if scenario != "still_running" {
            assert!(
                client.stop_adoption_source(&req).await.is_err(),
                "{scenario}"
            );
            assert!(
                client.shutdown_adoption_source(&req, 30).await.is_err(),
                "{scenario}"
            );
        }
        let writes = f.mutations();
        assert_eq!(writes.len(), 1, "{scenario}");
        assert_eq!(writes[0].path, SOURCE_STOP, "{scenario}");
    }
}

fn clone_request() -> pve_client::AdoptionCloneRequest {
    pve_client::AdoptionCloneRequest {
        adoption_id: "0190e0a0-0000-7000-8000-000000000001".parse().unwrap(),
        source_vmid: 9001,
        source_identity: pve_client::AdoptionSourceIdentity {
            smbios_uuid: SOURCE_UUID.parse().unwrap(),
            config_digest: DIGEST.into(),
        },
        new_vmid: 10001,
        name: "adoption-operation-123".into(),
    }
}

async fn clone_fake() -> Fake {
    let f = Fake::start().await;
    f.pool(&[9001])
        .vm(9001, None, true)
        .on(
            "GET",
            "/nodes/node-1/qemu/9001/config",
            json!({
                "smbios1": format!("uuid={SOURCE_UUID}"), "digest": DIGEST,
                "scsi0": "local:disk", "net0": "virtio=02:00:00:00:00:01"
            }),
        )
        .on(
            "GET",
            "/cluster/status",
            json!([{"type":"cluster", "quorate":1}]),
        )
        .on("GET", "/cluster/nextid", json!(10001))
        .on("POST", "/nodes/node-1/qemu/9001/clone", json!(common::UPID));
    f
}

#[tokio::test]
async fn clones_opted_in_source_with_full_clone_and_reserved_destination() {
    let f = clone_fake().await;
    let client = f.client();
    let candidate = client.get_adoption_candidate(9001).await.unwrap().unwrap();
    assert_eq!(
        candidate.identity,
        Some(clone_request().source_identity.clone())
    );
    client
        .clone_adoption_source(&clone_request())
        .await
        .unwrap();
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/nodes/node-1/qemu/9001/clone");
    let form: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(writes[0].body.as_bytes())
            .into_owned()
            .collect();
    assert_eq!(form.get("newid").unwrap(), "10001");
    assert_eq!(form.get("full").unwrap(), "1");
    assert_eq!(form.get("pool").unwrap(), "nephos");
    assert_eq!(form.get("name").unwrap(), "adoption-operation-123");
    assert_eq!(
        form.get("description").unwrap(),
        "nephos-adoption:0190e0a0-0000-7000-8000-000000000001"
    );
}

#[tokio::test]
async fn clone_refuses_a_pending_only_source_uuid_without_writes() {
    let f = clone_fake().await;
    // The default response includes the pending UUID, but the applied config has none.
    f.on(
        "GET",
        "/nodes/node-1/qemu/9001/config?current=1",
        json!({"digest": DIGEST}),
    );

    let result = f.client().clone_adoption_source(&clone_request()).await;
    assert!(matches!(result, Err(Error::Guard(_))), "{result:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
}

#[tokio::test]
async fn clone_refusals_never_write_source_or_submit_clone() {
    for case in [
        "tagged",
        "missing",
        "replaced",
        "no_identity",
        "changed_config",
        "occupied",
        "ambiguous",
        "low",
        "high",
    ] {
        let f = clone_fake().await;
        let mut req = clone_request();
        match case {
            "tagged" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/9001/config",
                    json!({"tags":"nephos-managed"}),
                );
            }
            "missing" => {
                f.pool(&[]);
            }
            "replaced" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/9001/config",
                    json!({"smbios1":"uuid=aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "digest":DIGEST}),
                );
            }
            "no_identity" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/9001/config",
                    json!({"digest":DIGEST}),
                );
            }
            "changed_config" => {
                f.on("GET", "/nodes/node-1/qemu/9001/config", json!({"smbios1":format!("uuid={SOURCE_UUID}"), "digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}));
            }
            "occupied" => {
                f.on_status("GET", "/cluster/nextid", 400, json!({"data":null,"message":"Parameter verification failed.","errors":{"vmid":"VM 10001 already exists"}}));
            }
            "ambiguous" => {
                f.on("GET", "/cluster/nextid", json!(10002));
            }
            "low" => req.new_vmid = 9999,
            "high" => req.new_vmid = 1_000_000_000,
            _ => unreachable!(),
        }
        assert!(
            f.client().clone_adoption_source(&req).await.is_err(),
            "{case}"
        );
        assert!(f.mutations().is_empty(), "{case}: {:?}", f.requests());
    }
}

const CLONE_UPID: &str = "UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmclone:9001:nephos@pve!panel:";
const MARKER: &str = "nephos-adoption:0190e0a0-0000-7000-8000-000000000001";
const COPY_UUID: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const COPY_GENID: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
const COPY_CONFIG: &str = "/nodes/node-1/qemu/10001/config?current=1";

fn copy_identity() -> pve_client::AdoptionCopyIdentity {
    pve_client::AdoptionCopyIdentity {
        smbios_uuid: COPY_UUID.parse().unwrap(),
        vmgenid: COPY_GENID.parse().unwrap(),
    }
}

fn copy_config() -> serde_json::Value {
    json!({
        "name": "adoption-operation-123", "description": MARKER,
        "tags": "other;example", "digest": DIGEST,
        "smbios1": format!("manufacturer=example,uuid={COPY_UUID}"), "vmgenid": COPY_GENID
    })
}

async fn finish_fake() -> Fake {
    let f = Fake::start().await;
    f.pool(&[10001])
        .on(
            "GET",
            &format!("/nodes/node-1/tasks/{CLONE_UPID}/status"),
            json!({"status":"stopped", "exitstatus":"OK"}),
        )
        .on("GET", COPY_CONFIG, copy_config())
        .on("PUT", "/nodes/node-1/qemu/10001/config", json!(null));
    f
}

#[tokio::test]
async fn rollback_refuses_a_copy_replaced_during_the_power_lookup() {
    let f = finish_fake().await;
    let mut replacement = copy_config();
    replacement["smbios1"] = json!(format!("uuid={SOURCE_UUID}"));
    replacement["vmgenid"] = json!(SOURCE_UUID);
    f.vm(10001, None, false)
        .on_seq("GET", COPY_CONFIG, vec![copy_config(), replacement])
        .on(
            "DELETE",
            "/nodes/node-1/qemu/10001",
            json!(DELETE_TASK.replace(":9001:", ":10001:")),
        );

    let result = f
        .client()
        .delete_adoption_copy(
            &clone_request(),
            &pve_client::Upid::parse(CLONE_UPID).unwrap(),
            &copy_identity(),
        )
        .await;
    assert!(matches!(result, Err(Error::Guard(_))), "{result:?}");
    assert!(f.mutations().is_empty(), "{:?}", f.requests());
    let requests = f.requests();
    let copy_reads: Vec<_> = requests
        .iter()
        .filter_map(|r| match r.path.strip_prefix("/nodes/node-1/qemu/10001") {
            Some("/config") if r.query == "current=1" => Some("config"),
            Some("/status/current") => Some("status"),
            _ => None,
        })
        .collect();
    assert_eq!(copy_reads, ["config", "status", "config"]);
}

#[tokio::test]
async fn finalize_merges_tags_and_removes_marker_with_digest() {
    let f = finish_fake().await;
    let upid = pve_client::Upid::parse(CLONE_UPID).unwrap();
    let client = f.client();
    let req = clone_request();
    let identity = client.observe_adoption_copy(&req, &upid).await.unwrap();
    assert_eq!(identity, copy_identity());
    assert!(f.mutations().is_empty());
    client
        .finish_adoption_clone(&req, &upid, &identity)
        .await
        .unwrap();
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/nodes/node-1/qemu/10001/config");
    let form: std::collections::HashMap<_, _> =
        url::form_urlencoded::parse(writes[0].body.as_bytes())
            .into_owned()
            .collect();
    assert_eq!(form["tags"], "other;example;nephos-managed");
    assert_eq!(form["description"], "");
    assert_eq!(form["digest"], DIGEST);
    assert!(
        f.requests()
            .iter()
            .any(|r| r.path.ends_with("/config") && r.query == "current=1")
    );
    let mut finalized = copy_config();
    finalized.as_object_mut().unwrap().remove("description");
    finalized["tags"] = json!("other;example;nephos-managed");
    f.on("GET", COPY_CONFIG, finalized);
    assert!(
        f.client()
            .finish_adoption_clone(&req, &upid, &identity)
            .await
            .is_err()
    );
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn finalize_refuses_replacements_even_with_the_exact_marker() {
    for (changed_uuid, changed_genid) in [(true, true), (true, false), (false, true)] {
        let f = finish_fake().await;
        let client = f.client();
        let req = clone_request();
        let upid = pve_client::Upid::parse(CLONE_UPID).unwrap();
        let identity = client.observe_adoption_copy(&req, &upid).await.unwrap();
        let mut replacement = copy_config();
        if changed_uuid {
            replacement["smbios1"] = json!(format!("uuid={SOURCE_UUID}"));
        }
        if changed_genid {
            replacement["vmgenid"] = json!(SOURCE_UUID);
        }
        f.on("GET", COPY_CONFIG, replacement);
        let result = client.finish_adoption_clone(&req, &upid, &identity).await;
        assert!(matches!(result, Err(Error::Guard(_))), "{result:?}");
        assert!(f.mutations().is_empty(), "{:?}", f.requests());
    }
}

#[tokio::test]
async fn observation_and_finalization_require_both_copy_identifiers() {
    for key in ["smbios1", "vmgenid"] {
        let f = finish_fake().await;
        let client = f.client();
        let req = clone_request();
        let upid = pve_client::Upid::parse(CLONE_UPID).unwrap();
        let mut config = copy_config();
        config.as_object_mut().unwrap().remove(key);
        f.on("GET", COPY_CONFIG, config);
        let observed = client.observe_adoption_copy(&req, &upid).await;
        assert!(
            matches!(observed, Err(Error::Guard(_))),
            "{key}: {observed:?}"
        );
        let result = client
            .finish_adoption_clone(&req, &upid, &copy_identity())
            .await;
        assert!(matches!(result, Err(Error::Guard(_))), "{key}: {result:?}");
        assert!(f.mutations().is_empty(), "{key}: {:?}", f.requests());
    }
}

#[tokio::test]
async fn finalize_refuses_unverified_targets_without_writes() {
    for case in [
        "wrong_task",
        "wrong_source",
        "running",
        "failed",
        "missing",
        "replacement",
        "partial_marker",
        "wrong_name",
        "digest",
        "locked",
        "source",
        "low",
    ] {
        let f = finish_fake().await;
        let mut req = clone_request();
        let mut upid = CLONE_UPID;
        match case {
            "wrong_task" => upid = common::UPID,
            "wrong_source" => req.source_vmid = 9002,
            "running" => {
                f.on(
                    "GET",
                    &format!("/nodes/node-1/tasks/{CLONE_UPID}/status"),
                    json!({"status":"running"}),
                );
            }
            "failed" => {
                f.on(
                    "GET",
                    &format!("/nodes/node-1/tasks/{CLONE_UPID}/status"),
                    json!({"status":"stopped", "exitstatus":"ERROR"}),
                );
            }
            "missing" => {
                f.pool(&[]);
            }
            "replacement" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/10001/config?current=1",
                    json!({"name":req.name, "tags":"nephos-managed", "digest":DIGEST}),
                );
            }
            "partial_marker" => {
                f.on("GET", "/nodes/node-1/qemu/10001/config?current=1", json!({"name":req.name, "description":format!("{MARKER}extra"), "digest":DIGEST}));
            }
            "wrong_name" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/10001/config?current=1",
                    json!({"name":"replacement", "description":MARKER, "digest":DIGEST}),
                );
            }
            "digest" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/10001/config?current=1",
                    json!({"name":req.name, "description":MARKER}),
                );
            }
            "locked" => {
                f.on(
                    "GET",
                    "/nodes/node-1/qemu/10001/config?current=1",
                    json!({"name":req.name, "description":MARKER, "digest":DIGEST, "lock":"clone"}),
                );
            }
            "source" => req.new_vmid = req.source_vmid,
            "low" => req.new_vmid = 9999,
            _ => unreachable!(),
        }
        assert!(
            f.client()
                .finish_adoption_clone(
                    &req,
                    &pve_client::Upid::parse(upid).unwrap(),
                    &copy_identity()
                )
                .await
                .is_err(),
            "{case}"
        );
        assert!(f.mutations().is_empty(), "{case}: {:?}", f.requests());
    }
}

#[tokio::test]
async fn finalize_digest_conflict_is_reported() {
    let f = finish_fake().await;
    f.on_status(
        "PUT",
        "/nodes/node-1/qemu/10001/config",
        409,
        json!({"message":"digest mismatch"}),
    );
    assert!(
        f.client()
            .finish_adoption_clone(
                &clone_request(),
                &pve_client::Upid::parse(CLONE_UPID).unwrap(),
                &copy_identity(),
            )
            .await
            .is_err()
    );
    let writes = f.mutations();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/nodes/node-1/qemu/10001/config");
    assert!(writes[0].body.contains(DIGEST));
}
