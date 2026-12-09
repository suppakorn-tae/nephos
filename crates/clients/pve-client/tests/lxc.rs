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
