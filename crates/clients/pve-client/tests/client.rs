//! Client behaviour against the fake server: auth, reads, tasks, and that each
//! step run twice gives the same result (ARC-03).

mod common;

use std::time::Duration;

use common::{Fake, SECRET, UPID};
use pve_client::{CloneRequest, Error, GuardViolation, PowerState, Upid, VmConfigUpdate, VmCreate};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");

#[tokio::test]
async fn token_is_sent_as_pve_api_token() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/version",
        json!({"version": "9.0.3", "release": "9.0"}),
    );
    let v = f.client().version().await.unwrap();
    assert_eq!(v.version, "9.0.3");
    assert_eq!(
        f.requests()[0].auth,
        format!("PVEAPIToken=nephos@pve!panel={SECRET}")
    );
}

#[tokio::test]
async fn api_errors_carry_status_and_message() {
    let f = Fake::start().await;
    f.on_status(
        "GET",
        "/nodes",
        403,
        json!({"data": null, "message": "Permission check failed"}),
    );
    match f.client().nodes().await.unwrap_err() {
        Error::Api {
            status: 403,
            message,
        } => assert_eq!(message, "Permission check failed"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn cluster_status_reports_quorum() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/cluster/status",
        json!([
            {"type": "cluster", "name": "lab", "quorate": 0, "nodes": 2},
            {"type": "node", "name": "node-1", "online": 1, "ip": "10.0.0.1"},
            {"type": "node", "name": "node-2", "online": 0}
        ]),
    );
    let s = f.client().cluster_status().await.unwrap();
    assert!(!s.quorate);
    assert_eq!(s.name.as_deref(), Some("lab"));
    assert_eq!(s.nodes.len(), 2);
    assert!(s.nodes[0].online && !s.nodes[1].online);

    f.on(
        "GET",
        "/cluster/status",
        json!([{"type": "node", "name": "solo", "online": 1}]),
    );
    assert!(f.client().cluster_status().await.unwrap().quorate);
}

#[tokio::test]
async fn nodes_are_listed() {
    let f = Fake::start().await;
    f.on(
        "GET",
        "/nodes",
        json!([{"node": "node-1", "status": "online", "maxcpu": 8, "maxmem": 1024}]),
    );
    let n = f.client().nodes().await.unwrap();
    assert_eq!(n[0].node, "node-1");
    assert_eq!(n[0].maxcpu, Some(8));
}

#[tokio::test]
async fn start_is_a_noop_when_already_running() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true)
        .vm(10004, TAG, false)
        .pool(&[10001, 10004]);
    f.on("POST", "/nodes/node-1/qemu/10004/status/start", json!(UPID));
    let c = f.client();

    assert_eq!(c.start_vm(10001).await.unwrap(), None);
    assert!(f.mutations().is_empty());

    let upid = c.start_vm(10004).await.unwrap().expect("a task");
    assert_eq!(upid.as_str(), UPID);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn stop_and_shutdown_are_noops_when_stopped() {
    let f = Fake::start().await;
    f.vm(10004, TAG, false)
        .vm(10001, TAG, true)
        .pool(&[10004, 10001]);
    f.on("POST", "/nodes/node-1/qemu/10001/status/stop", json!(UPID));
    f.on(
        "POST",
        "/nodes/node-1/qemu/10001/status/shutdown",
        json!(UPID),
    );
    let c = f.client();
    assert_eq!(c.stop_vm(10004).await.unwrap(), None);
    assert_eq!(c.shutdown_vm(10004).await.unwrap(), None);
    assert!(f.mutations().is_empty());
    assert!(c.stop_vm(10001).await.unwrap().is_some());
    assert!(c.shutdown_vm(10001).await.unwrap().is_some());
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn vm_status_reports_power_and_lock() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "running", "qmpstatus": "running", "lock": "clone", "name": "vm-10001"}),
    );
    let s = f.client().vm_status(10001).await.unwrap();
    assert_eq!(s.power(), PowerState::Running);
    assert_eq!(s.lock.as_deref(), Some("clone"));
}

#[tokio::test]
async fn delete_twice_gives_the_same_result() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on("DELETE", "/nodes/node-1/qemu/10001", json!(UPID));
    let c = f.client();

    assert!(c.delete_vm(10001).await.unwrap().is_some());
    let del = &f.mutations()[0];
    assert!(del.query.contains("purge=1"), "{}", del.query);

    // now it is gone from the pool: the retry does nothing
    f.pool(&[]);
    assert_eq!(c.delete_vm(10001).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn clone_twice_gives_the_same_result() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).vm(10050, TAG, false).pool(&[10001]);
    f.on("POST", "/nodes/node-1/qemu/10001/clone", json!(UPID));
    let c = f.client();
    let req = CloneRequest {
        source_vmid: 10001,
        new_vmid: 10050,
        name: Some("copy".into()),
        target_node: Some("node-2".into()),
        storage: Some("local-lvm".into()),
    };
    assert!(c.clone_vm(&req).await.unwrap().is_some());
    let body = &f.mutations()[0].body;
    for want in [
        "full=1",
        "pool=nephos",
        "target=node-2",
        "storage=local-lvm",
        "name=copy",
    ] {
        assert!(body.contains(want), "{body}");
    }
    // the first attempt created it; the retry finds it and does nothing
    f.pool(&[10001, 10050]);
    assert_eq!(c.clone_vm(&req).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn set_config_sends_form_and_delete_list() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on("PUT", "/nodes/node-1/qemu/10001/config", json!(null));
    f.client()
        .set_vm_config(
            10001,
            &VmConfigUpdate::new()
                .set("cores", 4)
                .set("tags", "nephos-managed;db")
                .delete("ipconfig1"),
        )
        .await
        .unwrap();
    let body = &f.mutations()[0].body;
    assert!(body.contains("cores=4"), "{body}");
    assert!(body.contains("delete=ipconfig1"), "{body}");
    assert!(body.contains("tags=nephos-managed%3Bdb"), "{body}");
}

#[tokio::test]
async fn add_tag_is_idempotent() {
    let f = Fake::start().await;
    f.vm(10001, Some("nephos-managed"), true).pool(&[10001]);
    f.on("PUT", "/nodes/node-1/qemu/10001/config", json!(null));
    let c = f.client();
    assert!(c.add_vm_tag(10001, "nephos-uid-abc").await.unwrap());
    assert!(
        f.mutations()[0]
            .body
            .contains("tags=nephos-managed%3Bnephos-uid-abc")
    );

    // Proxmox now reports the tag; adding it again changes nothing
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({"tags": "nephos-managed;nephos-uid-abc"}),
    );
    assert!(!c.add_vm_tag(10001, "nephos-uid-abc").await.unwrap());
    assert_eq!(f.mutations().len(), 1);
    assert!(c.add_vm_tag(10001, "bad tag").await.is_err());
}

fn upid() -> Upid {
    Upid::parse(UPID).unwrap()
}

#[tokio::test]
async fn wait_task_polls_until_stopped() {
    let f = Fake::start().await;
    f.on_seq(
        "GET",
        "/nodes/node-1/tasks/UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmstart:10001:nephos@pve!panel:/status",
        vec![
            json!({"status": "running"}),
            json!({"status": "running"}),
            json!({"status": "stopped", "exitstatus": "OK"}),
        ],
    );
    f.client()
        .wait_task(&upid(), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(f.requests().len(), 3);
}

#[tokio::test]
async fn wait_task_reports_failure_warnings_and_timeout() {
    let path = "/nodes/node-1/tasks/UPID:node-1:0003A2F1:00F4B5C2:6750A1B3:qmstart:10001:nephos@pve!panel:/status";
    let f = Fake::start().await;
    let c = f.client();

    f.on(
        "GET",
        path,
        json!({"status": "stopped", "exitstatus": "WARNINGS: 1"}),
    );
    c.wait_task(&upid(), Duration::from_secs(1)).await.unwrap();

    f.on(
        "GET",
        path,
        json!({"status": "stopped", "exitstatus": "can't lock file"}),
    );
    match c
        .wait_task(&upid(), Duration::from_secs(1))
        .await
        .unwrap_err()
    {
        Error::TaskFailed { exit_status, .. } => assert_eq!(exit_status, "can't lock file"),
        other => panic!("{other:?}"),
    }

    f.on("GET", path, json!({"status": "running"}));
    let e = c
        .wait_task(&upid(), Duration::from_millis(30))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::TaskTimeout { .. }), "{e:?}");
}

#[tokio::test]
async fn config_writes_carry_the_digest_from_the_guard_read() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/config",
        json!({"tags": "nephos-managed", "digest": "abc123"}),
    );
    f.on("PUT", "/nodes/node-1/qemu/10001/config", json!(null));
    let c = f.client();
    c.add_vm_tag(10001, "x").await.unwrap();
    c.set_vm_config(10001, &VmConfigUpdate::new().set("cores", 2))
        .await
        .unwrap();
    for put in f.mutations() {
        assert!(put.body.contains("digest=abc123"), "{}", put.body);
    }
}

#[test]
fn plain_http_is_only_allowed_on_loopback() {
    use pve_client::Config;
    assert!(Config::new("http://node-1.example.com:8006", "nephos@pve!panel", "s").is_err());
    assert!(Config::new("http://127.0.0.1:8006", "nephos@pve!panel", "s").is_ok());
    assert!(Config::new("https://node-1.example.com:8006", "nephos@pve!panel", "s").is_ok());
}

#[tokio::test]
async fn rrddata_is_fetched_through_the_guard() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/rrddata",
        json!([
            {"time": 1700000000, "cpu": 0.25, "mem": 1048576, "maxmem": 2097152,
             "netin": 12.5, "netout": 3.0, "diskread": 0.0, "diskwrite": 4.0, "disk": 100, "maxdisk": 200},
            {"time": 1700000300, "cpu": 0.5, "mem": 1048576}
        ]),
    );
    let points = f
        .client()
        .vm_rrddata(
            10001,
            pve_client::RrdTimeframe::Hour,
            Some(pve_client::RrdConsolidation::Max),
        )
        .await
        .unwrap();
    assert_eq!(points.len(), 2);
    assert_eq!(points[0].time, 1_700_000_000);
    assert_eq!(points[0].cpu, Some(0.25));
    assert_eq!(points[0].netout, Some(3.0));
    assert_eq!(points[1].maxdisk, None);
    let requests = f.requests();
    let query = &requests.last().unwrap().query;
    assert!(query.contains("timeframe=hour"), "{query}");
    assert!(query.contains("cf=MAX"), "{query}");

    assert!(matches!(
        f.client()
            .vm_rrddata(100, pve_client::RrdTimeframe::Day, None)
            .await,
        Err(Error::Guard(_))
    ));
}

fn vm_create() -> VmCreate {
    VmCreate::new(
        "node-1",
        10_050,
        "nephos-debian-20260101",
        "backup-nfs",
        "backup-nfs:import/debian-13.qcow2",
    )
    .resources(2, 2048)
    .net("vmbr0")
    .tag("template")
}

#[tokio::test]
async fn create_vm_sets_pool_tag_agent_import_and_cloudinit_and_is_retry_safe() {
    let f = Fake::start().await;
    f.pool(&[]);
    f.on("POST", "/nodes/node-1/qemu", json!(UPID));
    let c = f.client();

    let upid = c.create_vm(&vm_create()).await.unwrap().expect("a task");
    assert_eq!(upid.as_str(), UPID);
    let body = &f.mutations()[0].body;
    for want in [
        "vmid=10050",
        "name=nephos-debian-20260101",
        "pool=nephos",
        "tags=nephos-managed%3Btemplate",
        "agent=1",
        "scsi0=backup-nfs%3A0%2Cimport-from%3Dbackup-nfs%3Aimport%2Fdebian-13.qcow2",
        "ide2=backup-nfs%3Acloudinit",
        "boot=order%3Dscsi0",
        "cores=2",
        "memory=2048",
        "net0=virtio%2Cbridge%3Dvmbr0",
    ] {
        assert!(body.contains(want), "{want} not in {body}");
    }
    assert!(!body.contains("start="), "{body}");

    // the first attempt created it; the retry finds it and does nothing
    f.vm(10_050, TAG, false).pool(&[10_050]);
    assert_eq!(c.create_vm(&vm_create()).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn create_vm_is_refused_below_the_vmid_floor_without_any_request() {
    let f = Fake::start().await;
    let mut req = vm_create();
    req.vmid = 9_999;
    let err = f.client().create_vm(&req).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::VmidOutOfRange { .. })
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn create_vm_refuses_an_invalid_request_without_any_request() {
    let f = Fake::start().await;
    let mut req = vm_create();
    req.import_volid = "backup-nfs:vm-100-disk-0".into();
    assert!(matches!(
        f.client().create_vm(&req).await,
        Err(Error::Config(_))
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn create_vm_never_touches_a_pool_member_without_the_tag() {
    let f = Fake::start().await;
    f.vm(10_050, None, false).pool(&[10_050]);
    f.on("POST", "/nodes/node-1/qemu", json!(UPID));
    let err = f.client().create_vm(&vm_create()).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::MissingTag { .. })
    ));
    assert!(f.mutations().is_empty());
}
