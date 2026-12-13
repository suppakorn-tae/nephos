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
    assert_eq!(c.shutdown_vm(10004, 30).await.unwrap(), None);
    assert!(f.mutations().is_empty());
    assert!(c.stop_vm(10001).await.unwrap().is_some());
    assert!(c.shutdown_vm(10001, 30).await.unwrap().is_some());
    let m = f.mutations();
    assert_eq!(m.len(), 2);
    assert!(m[0].body.contains("overrule-shutdown=1"), "{}", m[0].body);
    assert!(m[1].body.contains("timeout=30"), "{}", m[1].body);
}

#[tokio::test]
async fn vm_status_reports_power_and_lock() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on(
        "GET",
        "/nodes/node-1/qemu/10001/status/current",
        json!({"status": "running", "qmpstatus": "running", "lock": "clone", "name": "vm-10001", "uptime": 12345}),
    );
    let s = f.client().vm_status(10001).await.unwrap();
    assert_eq!(s.power(), PowerState::Running);
    assert_eq!(s.lock.as_deref(), Some("clone"));
    assert_eq!(s.uptime, Some(12345));
}

#[tokio::test]
async fn delete_twice_gives_the_same_result() {
    let f = Fake::start().await;
    f.vm(10001, TAG, true).pool(&[10001]);
    f.on("DELETE", "/nodes/node-1/qemu/10001", json!(UPID));
    let c = f.client();

    assert!(c.delete_vm(10001).await.unwrap().is_some());
    let del = &f.mutations()[0];
    assert!(!del.query.contains("purge"), "{}", del.query);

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
async fn vm_mutation_check_excludes_the_console_proxy() {
    let f = Fake::start().await;
    let client = f.client();
    let path = "/nodes/node-1/tasks";
    f.on("GET", path, json!([{"type": "vncproxy"}]));
    assert!(client.node_has_active_tasks("node-1", 10001).await.unwrap());
    assert!(
        !client
            .node_has_active_vm_mutations("node-1", 10001)
            .await
            .unwrap()
    );
    f.on(
        "GET",
        path,
        json!([{"type": "vncproxy"}, {"type": "qmstart"}]),
    );
    assert!(
        client
            .node_has_active_vm_mutations("node-1", 10001)
            .await
            .unwrap()
    );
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

const TOKEN: &str = "0190e0a0-0000-7000-8000-000000000001";
const CONFIG: &str = "/nodes/node-1/qemu/10050/config";

fn vm_create() -> VmCreate {
    VmCreate::new(
        "node-1",
        10_050,
        "nephos-debian-20260101",
        "backup-nfs",
        "backup-nfs:import/debian-13.qcow2",
        TOKEN,
    )
    .resources(2, 2048)
    .net("vmbr0")
}

/// What Proxmox answers for the config of VM 10050.
fn config(f: &Fake, tags: Option<&str>, description: Option<&str>) {
    let mut c = json!({"name": "nephos-debian-20260101", "digest": "abc"});
    if let Some(t) = tags {
        c["tags"] = json!(t);
    }
    if let Some(d) = description {
        c["description"] = json!(d);
    }
    f.on("GET", CONFIG, c);
}

fn token_line() -> String {
    format!("nephos-create-token={TOKEN}")
}

fn refused(r: pve_client::Result<bool>) -> bool {
    matches!(
        r,
        Err(Error::Guard(
            GuardViolation::CreateRecoveryRefused { .. }
                | GuardViolation::NotInPool { .. }
                | GuardViolation::VmidOutOfRange { .. }
        ))
    )
}

#[tokio::test]
async fn create_vm_sets_pool_token_agent_import_and_cloudinit_but_no_tags() {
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
        "description=nephos-create-token%3D0190e0a0-0000-7000-8000-000000000001",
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
    // tags at create need VM.Config.Options on /vms/<id>, which a pool ACL
    // cannot grant: they are added by finish_untagged_create instead
    assert!(!body.contains("tags="), "{body}");
    assert!(!body.contains("start="), "{body}");
}

#[tokio::test]
async fn create_vm_sends_nothing_when_the_vmid_is_in_the_pool_with_or_without_tags() {
    let f = Fake::start().await;
    f.on("POST", "/nodes/node-1/qemu", json!(UPID));
    let c = f.client();
    for tags in [None, TAG] {
        f.vm(10_050, tags, false).pool(&[10_050]);
        assert_eq!(c.create_vm(&vm_create()).await.unwrap(), None);
    }
    assert!(f.mutations().is_empty());
    // the strict reader still refuses the untagged VM: nothing was loosened
    f.vm(10_050, None, false).pool(&[10_050]);
    assert!(matches!(
        c.find_vm(10_050).await,
        Err(Error::Guard(GuardViolation::MissingTag { .. }))
    ));
}

#[tokio::test]
async fn a_crash_after_create_is_finished_by_the_retry() {
    let f = Fake::start().await;
    f.pool(&[]);
    f.on("POST", "/nodes/node-1/qemu", json!(UPID));
    f.on("PUT", CONFIG, json!(null));
    let c = f.client();
    c.create_vm(&vm_create()).await.unwrap().expect("a task");

    // the process died here: the VM exists, in the pool, untagged
    f.pool(&[10_050]);
    config(&f, None, Some(&token_line()));
    assert_eq!(c.create_vm(&vm_create()).await.unwrap(), None);
    assert!(c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    let put = &f.mutations()[1];
    assert!(put.body.contains("tags=nephos-managed"), "{}", put.body);
    assert!(put.body.contains("digest=abc"), "{}", put.body);

    // and once more after the tag is there: the same result, nothing sent
    config(&f, TAG, Some(&token_line()));
    assert!(!c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn the_whole_flow_twice_gives_the_same_result() {
    let f = Fake::start().await;
    f.pool(&[]);
    f.on("POST", "/nodes/node-1/qemu", json!(UPID));
    f.on("PUT", CONFIG, json!(null));
    let c = f.client();
    assert!(c.create_vm(&vm_create()).await.unwrap().is_some());
    f.pool(&[10_050]);
    config(&f, None, Some(&token_line()));
    assert!(c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    // second run of every step
    config(&f, TAG, Some(&token_line()));
    assert_eq!(c.create_vm(&vm_create()).await.unwrap(), None);
    assert!(!c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn finishing_a_create_is_refused_unless_every_check_holds() {
    let f = Fake::start().await;
    f.on("PUT", CONFIG, json!(null));
    let c = f.client();
    let other = "nephos-create-token=0190e0a0-0000-7000-8000-0000000000ff";

    // token of another create
    f.pool(&[10_050]);
    config(&f, None, Some(other));
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    // no token at all (somebody else's VM that happens to sit in the pool)
    config(&f, None, None);
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    config(&f, None, Some("a database server"));
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    // tagged by someone else, even with the right token
    config(&f, Some("prod"), Some(&token_line()));
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    config(&f, Some("nephos-managed;prod"), Some(other));
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    // not a member of the Nephos pool
    f.pool(&[]);
    config(&f, None, Some(&token_line()));
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    // a lookalike in the pool that is a container, not a VM
    f.pool_of("lxc", &[10_050]);
    assert!(refused(c.finish_untagged_create(10_050, TOKEN).await));
    // out of range: not even a request
    let before = f.requests().len();
    assert!(refused(c.finish_untagged_create(9_999, TOKEN).await));
    assert_eq!(f.requests().len(), before);
    // an invalid token never reaches Proxmox
    assert!(c.finish_untagged_create(10_050, "x; delete").await.is_err());
    assert_eq!(f.requests().len(), before);

    assert!(f.mutations().is_empty(), "nothing was touched");
}

#[tokio::test]
async fn a_spoofed_description_is_refused() {
    let f = Fake::start().await;
    f.pool(&[10_050]);
    f.on("PUT", CONFIG, json!(null));
    let c = f.client();
    let upper = token_line().to_uppercase();
    for spoof in [
        // token as a substring, with text before or after
        format!("my notes {}", token_line()),
        format!("{} and more", token_line()),
        // several lines: the token on one of them
        format!("x\n{}", token_line()),
        format!("{}\nsecond line", token_line()),
        format!("{}\n\n#extra", token_line()),
        // upper case, inner whitespace, other prefix
        upper,
        token_line().replace('=', " = "),
        token_line().replace("create-token", "create-token "),
        format!("nephos-create-token:{TOKEN}"),
        format!("x-{}", token_line()),
        String::new(),
    ] {
        config(&f, None, Some(&spoof));
        assert!(
            refused(c.finish_untagged_create(10_050, TOKEN).await),
            "{spoof:?}"
        );
    }
    // the exact line with padding around it is the real one
    config(&f, None, Some(&format!("\n {} \n", token_line())));
    assert!(c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    assert_eq!(f.mutations().len(), 1, "only the genuine one was tagged");
}

#[tokio::test]
async fn tokens_must_be_canonical_uuids_at_both_entry_points() {
    let f = Fake::start().await;
    f.pool(&[]);
    let c = f.client();
    for bad in [
        "deadbeef",
        "--------",
        "0190E0A0-0000-7000-8000-000000000001",
        "0190e0a000007000800000000000000001",
        "{0190e0a0-0000-7000-8000-000000000001}",
        "0190e0a0-0000-7000-8000-000000000001\n",
    ] {
        let mut req = vm_create();
        req.create_token = bad.into();
        assert!(
            matches!(c.create_vm(&req).await, Err(Error::Config(_))),
            "{bad:?}"
        );
        assert!(
            matches!(
                c.finish_untagged_create(10_050, bad).await,
                Err(Error::Config(_))
            ),
            "{bad:?}"
        );
    }
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn a_locked_vm_is_not_tagged_and_the_error_is_retryable() {
    let f = Fake::start().await;
    f.pool(&[10_050]);
    f.on("PUT", CONFIG, json!(null));
    let c = f.client();
    // the create task is still running: Proxmox shows the VM with lock=create
    f.on(
        "GET",
        CONFIG,
        json!({"description": token_line(), "lock": "create", "digest": "abc"}),
    );
    let err = c.finish_untagged_create(10_050, TOKEN).await.unwrap_err();
    assert!(
        matches!(err, Error::Locked { vmid: 10_050, .. }),
        "not a guard violation: {err}"
    );
    assert!(f.mutations().is_empty());
    // the lock is gone on the next try: it is tagged
    config(&f, None, Some(&token_line()));
    assert!(c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn a_digest_conflict_on_the_tag_write_is_an_error_and_the_retry_works() {
    let f = Fake::start().await;
    f.pool(&[10_050]);
    config(&f, None, Some(&token_line()));
    // Proxmox refuses the write because the config changed after our read
    f.on_status(
        "PUT",
        CONFIG,
        400,
        json!({"message": "detected modified configuration - file changed by other user! Try again"}),
    );
    let c = f.client();
    let err = c.finish_untagged_create(10_050, TOKEN).await.unwrap_err();
    assert!(matches!(err, Error::Api { status: 400, .. }), "{err}");
    assert!(
        !matches!(err, Error::Guard(_)),
        "a conflict is retryable, not a guard violation"
    );
    assert_eq!(f.mutations().len(), 1, "not retried blindly");
    // the retry reads the fresh config (with its new digest) and succeeds
    f.on("PUT", CONFIG, json!(null));
    f.on(
        "GET",
        CONFIG,
        json!({"description": token_line(), "digest": "def"}),
    );
    assert!(c.finish_untagged_create(10_050, TOKEN).await.unwrap());
    assert!(f.mutations()[1].body.contains("digest=def"));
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
