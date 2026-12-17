//! LXC containers for the VPC gateway (NET-11): guarded create, power, delete.

mod common;

use common::{Fake, UPID};
use pve_client::{Error, GuardViolation, LxcCreate, LxcNet};
use serde_json::json;

const TAG: Option<&str> = Some("nephos-managed");

fn create() -> LxcCreate {
    LxcCreate::new("node-1", 10_100, "local:vztmpl/debian-13.tar.zst")
        .hostname("vpc-abc123")
        .resources(1, 256)
        .rootfs("local-lvm", 4)
        .net(
            LxcNet::new("vmbr0")
                .address("10.10.40.2/24", "10.10.40.1")
                .mtu(1450),
        )
        .tag("vpc-abc")
}

#[tokio::test]
async fn create_sends_the_guard_pool_and_tag_and_is_retry_safe() {
    let f = Fake::start().await;
    f.pool_of("lxc", &[]);
    f.on("POST", "/nodes/node-1/lxc", json!(UPID));
    let c = f.client();

    let upid = c.create_lxc(&create()).await.unwrap().expect("a task");
    assert_eq!(upid.as_str(), UPID);
    let body = &f.mutations()[0].body;
    for want in [
        "vmid=10100",
        "ostemplate=local%3Avztmpl%2Fdebian-13.tar.zst",
        "pool=nephos",
        "tags=nephos-managed%3Bvpc-abc",
        "unprivileged=1",
        "hostname=vpc-abc123",
        "rootfs=local-lvm%3A4",
        "net0=",
        "bridge%3Dvmbr0",
        "mtu%3D1450",
    ] {
        assert!(body.contains(want), "{body}");
    }
    assert!(!body.contains("start="), "{body}");
    assert!(!body.contains("cpuunits="), "{body}");
    assert!(!body.contains("swap="), "{body}");

    // the container exists now: the retry creates nothing
    f.lxc(10_100, TAG, false).pool_of("lxc", &[10_100]);
    assert_eq!(c.create_lxc(&create()).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn create_prepares_the_guarded_post_only_after_a_successful_pool_lookup() {
    let f = Fake::start().await;
    let c = f.client();
    let req = create();
    f.on_status("GET", "/pools/nephos", 503, json!(null));
    assert!(matches!(
        c.prepare_lxc_create(&req).await,
        Err(Error::Api { status: 503, .. })
    ));
    assert!(f.mutations().is_empty());

    f.pool_of("lxc", &[]);
    f.on_status("POST", "/nodes/node-1/lxc", 503, json!(null));
    let post = c.prepare_lxc_create(&req).await.unwrap().unwrap();
    assert!(f.mutations().is_empty());
    assert!(matches!(post.await, Err(Error::Api { status: 503, .. })));
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn create_sends_cpuunits() {
    let f = Fake::start().await;
    f.pool_of("lxc", &[]);
    f.on("POST", "/nodes/node-1/lxc", json!(UPID));

    f.client().create_lxc(&create().cpuunits(50)).await.unwrap();
    let body = &f.mutations()[0].body;
    assert!(
        body.split('&').any(|field| field == "cpuunits=50"),
        "{body}"
    );
}

#[tokio::test]
async fn create_sends_swap_zero() {
    let f = Fake::start().await;
    f.pool_of("lxc", &[]);
    f.on("POST", "/nodes/node-1/lxc", json!(UPID));

    f.client().create_lxc(&create().swap(0)).await.unwrap();
    let body = &f.mutations()[0].body;
    assert!(body.split('&').any(|field| field == "swap=0"), "{body}");
}

#[tokio::test]
async fn create_is_refused_below_the_vmid_floor_without_any_request() {
    let f = Fake::start().await;
    let req = LxcCreate::new("node-1", 9_999, "local:vztmpl/debian-13.tar.zst");
    let err = f.client().create_lxc(&req).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::VmidOutOfRange { .. })
    ));
    assert!(f.requests().is_empty());
}

#[tokio::test]
async fn power_is_a_noop_when_already_there() {
    let f = Fake::start().await;
    f.lxc(10_100, TAG, true)
        .lxc(10_101, TAG, false)
        .pool_of("lxc", &[10_100, 10_101]);
    f.on("POST", "/nodes/node-1/lxc/10100/status/stop", json!(UPID));
    f.on("POST", "/nodes/node-1/lxc/10101/status/start", json!(UPID));
    let c = f.client();
    assert_eq!(c.start_lxc(10_100).await.unwrap(), None);
    assert!(c.stop_lxc(10_100).await.unwrap().is_some());
    assert!(c.start_lxc(10_101).await.unwrap().is_some());
    assert_eq!(f.mutations().len(), 2);
}

#[tokio::test]
async fn start_on_sends_post_to_expected_node() {
    let f = Fake::start().await;
    let upid = "UPID:node-2:0003A2F1:00F4B5C2:6750A1B3:vzstart:10100:nephos@pve!panel:";
    let path = "/nodes/node-2/lxc/10100/status/start";
    f.on(
        "GET",
        "/pools/nephos",
        json!({"members": [{"type": "lxc", "vmid": 10_100, "node": "node-2"}]}),
    )
    .on(
        "GET",
        "/nodes/node-2/lxc/10100/config",
        json!({"tags": TAG}),
    )
    .on_seq(
        "GET",
        "/nodes/node-2/lxc/10100/status/current",
        vec![json!({"status": "stopped"}), json!({"status": "running"})],
    )
    .on("POST", path, json!(upid));
    let c = f.client();

    let task = c.start_lxc_on(10_100, "node-2").await.unwrap().unwrap();
    assert_eq!(task.as_str(), upid);
    assert_eq!(c.start_lxc_on(10_100, "node-2").await.unwrap(), None);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    assert_eq!(mutations[0].method, "POST");
    assert_eq!(mutations[0].path, path);
}

#[tokio::test]
async fn start_on_refuses_when_container_is_on_another_node() {
    let f = Fake::start().await;
    f.lxc(10_100, TAG, false).pool_of("lxc", &[10_100]);

    let err = f.client().start_lxc_on(10_100, "node-2").await.unwrap_err();
    assert!(matches!(
        err,
        Error::WrongNode { vmid: 10_100, ref expected, ref found }
            if expected == "node-2" && found == "node-1"
    ));
    assert_eq!(
        err.to_string(),
        "container 10100 is on node `node-1`, expected `node-2`"
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn start_on_returns_none_when_already_running() {
    let f = Fake::start().await;
    f.lxc(10_100, TAG, true).pool_of("lxc", &[10_100]);

    assert_eq!(
        f.client().start_lxc_on(10_100, "node-1").await.unwrap(),
        None
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn start_on_keeps_guard_refusal_for_untagged_container() {
    let f = Fake::start().await;
    f.lxc(10_100, None, false).pool_of("lxc", &[10_100]);

    let err = f.client().start_lxc_on(10_100, "node-2").await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::MissingTag { vmid: 10_100, .. })
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn stop_on_refuses_when_container_is_on_another_node() {
    let f = Fake::start().await;
    f.lxc(10_100, TAG, true).pool_of("lxc", &[10_100]);

    let err = f.client().stop_lxc_on(10_100, "node-2").await.unwrap_err();
    assert!(matches!(
        err,
        Error::WrongNode { vmid: 10_100, expected, found }
            if expected == "node-2" && found == "node-1"
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn stop_on_keeps_guard_refusal_for_untagged_container() {
    let f = Fake::start().await;
    f.lxc(10_100, None, true).pool_of("lxc", &[10_100]);

    let err = f.client().stop_lxc_on(10_100, "node-1").await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::MissingTag { vmid: 10_100, .. })
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn shutdown_on_sends_post_once() {
    let f = Fake::start().await;
    let path = "/nodes/node-1/lxc/10100/status/shutdown";
    f.lxc(10_100, TAG, true)
        .pool_of("lxc", &[10_100])
        .on_seq(
            "GET",
            "/nodes/node-1/lxc/10100/status/current",
            vec![json!({"status": "running"}), json!({"status": "stopped"})],
        )
        .on("POST", path, json!(UPID));
    let c = f.client();

    let task = c.shutdown_lxc_on(10_100, "node-1").await.unwrap().unwrap();
    assert_eq!(task.as_str(), UPID);
    assert_eq!(c.shutdown_lxc_on(10_100, "node-1").await.unwrap(), None);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    assert_eq!(mutations[0].method, "POST");
    assert_eq!(mutations[0].path, path);
}

#[tokio::test]
async fn prepared_power_on_posts_to_the_expected_node_after_a_later_move() {
    let f = Fake::start().await;
    let path = "/nodes/node-1/lxc/10100/status/start";
    f.lxc(10_100, TAG, false)
        .pool_of("lxc", &[10_100])
        .on("POST", path, json!(UPID));
    let c = f.client();

    let start = c
        .prepare_lxc_start_on(10_100, "node-1")
        .await
        .unwrap()
        .unwrap();
    // The container moves after the lookup: the POST still names the expected
    // node, so it can never reach the guest's new node.
    f.on(
        "GET",
        "/pools/nephos",
        json!({"members": [{"type": "lxc", "vmid": 10_100, "node": "node-2"}]}),
    );
    assert_eq!(start.await.unwrap().as_str(), UPID);
    let mutations = f.mutations();
    assert_eq!(mutations.len(), 1);
    assert_eq!(mutations[0].path, path);
}

#[tokio::test]
async fn prepared_power_on_refuses_wrong_node_and_skips_settled_state() {
    let f = Fake::start().await;
    f.lxc(10_100, TAG, true).pool_of("lxc", &[10_100]);
    let c = f.client();

    for err in [
        c.prepare_lxc_start_on(10_100, "node-2")
            .await
            .err()
            .unwrap(),
        c.prepare_lxc_stop_on(10_100, "node-2").await.err().unwrap(),
    ] {
        assert!(matches!(
            err,
            Error::WrongNode { vmid: 10_100, ref expected, ref found }
                if expected == "node-2" && found == "node-1"
        ));
    }
    assert!(
        c.prepare_lxc_start_on(10_100, "node-1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn a_container_without_the_tag_is_refused() {
    let f = Fake::start().await;
    f.lxc(10_101, Some("web"), true).pool_of("lxc", &[10_101]);
    let err = f.client().start_lxc(10_101).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::MissingTag { .. })
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn a_vmid_in_the_pool_as_a_vm_is_not_a_container() {
    let f = Fake::start().await;
    f.vm(10_001, TAG, false).pool_mixed(&[("qemu", 10_001)]);
    let err = f.client().lxc_status(10_001).await.unwrap_err();
    assert!(matches!(
        err,
        Error::Guard(GuardViolation::NotInPool { .. })
    ));
    assert!(f.mutations().is_empty());
}

#[tokio::test]
async fn delete_twice_gives_the_same_result() {
    let f = Fake::start().await;
    f.lxc(10_100, TAG, false).pool_of("lxc", &[10_100]);
    f.on("DELETE", "/nodes/node-1/lxc/10100", json!(UPID));
    let c = f.client();
    assert!(c.delete_lxc(10_100).await.unwrap().is_some());
    assert_eq!(f.mutations().len(), 1);

    f.pool_of("lxc", &[]);
    assert_eq!(c.delete_lxc(10_100).await.unwrap(), None);
    assert_eq!(f.mutations().len(), 1);
}

#[tokio::test]
async fn delete_distinguishes_a_preflight_503_from_a_delete_503() {
    let f = Fake::start().await;
    let c = f.client();
    f.on_status("GET", "/pools/nephos", 503, json!(null));
    assert!(matches!(
        c.delete_lxc(10_100).await.unwrap_err(),
        Error::LxcDeletePreflight(source) if matches!(*source, Error::Api { status: 503, .. })
    ));
    assert!(f.mutations().is_empty());

    f.lxc(10_100, TAG, false).pool_of("lxc", &[10_100]);
    f.on_status("GET", "/nodes/node-1/lxc/10100/config", 503, json!(null));
    assert!(matches!(
        c.delete_lxc(10_100).await.unwrap_err(),
        Error::LxcDeletePreflight(source) if matches!(*source, Error::Api { status: 503, .. })
    ));
    assert!(f.mutations().is_empty());

    f.lxc(10_100, TAG, false);
    f.on_status("DELETE", "/nodes/node-1/lxc/10100", 503, json!(null));
    let delete = c.prepare_lxc_delete(10_100).await.unwrap().unwrap();
    assert!(f.mutations().is_empty());
    assert!(matches!(
        delete.await.unwrap_err(),
        Error::Api { status: 503, .. }
    ));
    assert_eq!(f.mutations().len(), 1);

    f.on("DELETE", "/nodes/node-1/lxc/10100", json!(UPID));
    assert_eq!(c.delete_lxc(10_100).await.unwrap().unwrap().as_str(), UPID);
}

#[tokio::test]
async fn prepare_stop_retries_status_reads_without_sending_a_post() {
    let f = Fake::start().await;
    let c = f.client();
    f.lxc(10_100, TAG, true).pool_of("lxc", &[10_100]);
    let status_path = "/nodes/node-1/lxc/10100/status/current";
    for code in [404, 503] {
        f.on_status("GET", status_path, code, json!(null));
        assert!(matches!(c.prepare_lxc_stop(10_100).await,
            Err(Error::Api { status, .. }) if status == code));
        assert!(f.mutations().is_empty());
    }
    f.on("GET", status_path, json!({"status":"running"}));
    f.on("POST", "/nodes/node-1/lxc/10100/status/stop", json!(UPID));
    let stop = c.prepare_lxc_stop(10_100).await.unwrap().unwrap();
    assert!(f.mutations().is_empty());
    assert_eq!(stop.await.unwrap().as_str(), UPID);
    assert_eq!(f.mutations().len(), 1);
}
